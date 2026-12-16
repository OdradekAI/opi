"""Assert the pinned provider initialization, retry and wire contracts."""

from __future__ import annotations

from collections import defaultdict
import re

from lifecycle.replay_telemetry import require


PROFILES = ("node", "bun", "bun-standalone", "node-worker", "workerd-browser", "workerd-node")
OAUTH_CLIENT = "9d1c250a-e61b-44d9-88ed-5944d1962f5e"
SUCCESS = ["start", "text_start", ["text_delta", "Hello"], "text_end", "done"]
REFRESH = {
    "refresh-first": ["ready"] * 8,
    "refresh-recover": ["ready"] * 7 + ["refresh-failed"],
    "warm": ["ready"] * 2,
}


def shape(stop="stop", statuses=(200,), error=None):
    if stop == "stop":
        timeline, text = [*SUCCESS], "Hello"
    else:
        timeline, text = ["error"], ""
    hooks = ["payload", *(["response", status] for status in statuses)] if statuses else []
    return {"trace": hooks + timeline, "stop": stop, "text": text, "error": error}


def row(protocol, stage, index, unsupported=False):
    if stage == "pre-cancel" or stage == "setup-fail" and index == 0:
        outcome, statuses = shape("aborted", (), "aborted"), []
    elif stage == "setup-fail":
        outcome, statuses = shape("error", (), "setup"), []
    elif stage == "loader-fail":
        outcome, statuses = shape("error", (), "callback"), []
    elif stage in {"eval-fail", "eval-next"}:
        outcome, statuses = shape("error", (), "evaluation"), []
    elif unsupported:
        outcome, statuses = shape("error", (), "opaque-import"), []
    elif stage == "http-fail":
        outcome, statuses = shape("error", (503,), "http"), [503]
    else:
        statuses = [503, 200] if stage == "retry" else [200]
        outcome = shape(statuses=statuses)
    return {"id": f"{protocol}/{stage}/{index}", **outcome}, statuses


def route_expectations(protocol):
    stages = [("pre-cancel", 1), ("cold", 8), ("http-fail", 2), ("next", 2)]
    if protocol == "anthropic":
        stages.append(("retry", 2))
    return stages + [("setup-fail", 8), ("setup-next", 2)]


def check_wire(wire, expected, label):
    steps = defaultdict(list)
    for entry in wire:
        call = entry["id"]
        body, headers = entry["body"], entry["headers"]
        require(entry["method"], "POST", f"{label} {call} method")
        require(entry["attempt"], len(steps[call]) + 1, f"{label} {call} attempt")
        steps[call].append(entry["status"])
        require(headers["content-type"].split(";")[0], "application/json", f"{label} {call} content type")
        if call.startswith("anthropic/"):
            require(entry["path"], "/v1/messages?beta=true", f"{label} {call} endpoint")
            require(headers["x-api-key"], "fixture-anthropic-key", f"{label} {call} auth")
            require(headers.get("anthropic-version"), "2023-06-01", f"{label} {call} version")
            require(headers.get("authorization"), None, f"{label} {call} no bearer")
            require(body, {"model": "claude-sonnet-4-6", "stream": True, "max_tokens": 256, "messages": [
                {"role": "user", "content": [{"type": "text", "text": f"hello {call}"}]},
            ]}, f"{label} {call} body")
        elif call.startswith("bedrock/"):
            require(entry["path"], "/model/fixture.model-1/converse-stream", f"{label} {call} endpoint")
            require(headers["x-amz-security-token"], "fixture-scoped-session", f"{label} {call} session token")
            require(bool(re.fullmatch(
                r"AWS4-HMAC-SHA256 Credential=FIXTURESCOPEDKEY/\d{8}/us-west-2/bedrock/aws4_request,"
                r" SignedHeaders=[^,]+, Signature=[a-f0-9]{64}", headers["authorization"],
            )), True, f"{label} {call} signing scope")
            require(body, {"messages": [{"role": "user", "content": [{"text": f"hello {call}"}]}],
                           "inferenceConfig": {"maxTokens": 256}}, f"{label} {call} body")
        else:
            require(entry["path"], "/v1/oauth/token", f"{label} {call} endpoint")
            require(headers.get("authorization"), None, f"{label} {call} auth")
            require(body, {"client_id": OAUTH_CLIENT, "grant_type": "refresh_token", "refresh_token": call},
                    f"{label} {call} body")
    require(dict(steps), expected, f"{label} wire status and retry order per label")


def validate(observation, profile, observed=True):
    trace = observation["trace"]
    rust = profile == "rust"
    browser = profile == "workerd-browser"
    node_edge = profile == "workerd-node"
    static = profile == "bun-standalone"
    evaluate = not rust and observed
    before = ["bedrock", "oauth"] if evaluate and static else []
    core_loads = before + (["anthropic"] if evaluate else [])
    bed_loads = core_loads + (["bedrock"] if evaluate and not browser and not static else [])
    all_loads = bed_loads + (["oauth"] if evaluate and not browser and not static else [])
    require(trace["before"], [0, 0] if rust else before, f"{profile} boot")
    require(observation["max_cold"], {"anthropic": 8, "bedrock": 0 if browser else 8},
            f"{profile} first sends overlap")
    if rust:
        require(trace["shared_http"], True, "Rust registration shares the process HTTP client")
    else:
        require(trace["after"], all_loads, f"{profile} final evaluation order")
    wire = {}
    outcomes = {}
    for protocol in ("anthropic", "bedrock"):
        calls = 0
        scenarios = route_expectations(protocol)
        require(len(trace[protocol]), len(scenarios), f"{profile} {protocol} wave count")
        for (stage, count), step in zip(scenarios, trace[protocol], strict=True):
            calls += 0 if stage == "pre-cancel" else count
            require(step["stage"], stage, f"{profile} {protocol} stage")
            require(step["calls"], calls, f"{profile} {protocol} resolver calls")
            if not rust:
                if protocol == "anthropic":
                    expected_loads = before if stage == "pre-cancel" else core_loads
                else:
                    expected_loads = core_loads if stage == "pre-cancel" else bed_loads
                require(step["loads"], expected_loads, f"{profile} {protocol} {stage} evaluations")
            expected_rows = []
            for index in range(count):
                result, statuses = row(protocol, stage, index, browser and protocol == "bedrock")
                if statuses:
                    wire[result["id"]] = statuses
                expected_rows.append(result)
            require(step["rows"], expected_rows, f"{profile} {protocol} {stage} pipeline")
            if not (browser and protocol == "bedrock"):
                outcomes[f"{protocol}/{stage}"] = step["rows"]
    if not rust:
        loader = trace["loaders"]
        for key, value in {"callbacksBeforeRelease": 8, "calls": 10, "imports": 10, "evaluations": 1}.items():
            require(loader[key], value, f"{profile} {key}")
        for name, stages in (("callback", [("loader-fail", 8), ("loader-next", 2)]),
                             ("evaluation", [("eval-fail", 8), ("eval-next", 2)])):
            values = []
            for stage, count in stages:
                for index in range(count):
                    result, statuses = row("anthropic", stage, index)
                    values.append(result)
                    if statuses:
                        wire[result["id"]] = statuses
            require(loader[name], values, f"{profile} {name} failure and follow-up")
    oauth = trace["oauth"]
    require(oauth["configured"], True, f"{profile} check before OAuth loading")
    if not rust:
        require(oauth["before"], bed_loads, f"{profile} OAuth readiness check does not evaluate the flow")
    for stage, count in (("first", 8), ("same", 2), ("fresh", 2)):
        failure = browser or node_edge and stage != "fresh"
        expected = ["opaque-import" if failure else "ready"] * count
        if rust:
            require(oauth[stage], expected, f"{profile} OAuth {stage}")
        else:
            require(oauth[stage], {"rows": expected, "loads": bed_loads if failure else all_loads},
                    f"{profile} OAuth {stage}")
    refresh = oauth["refresh"]
    require(set(refresh), set() if browser else set(REFRESH), f"{profile} OAuth refresh stages")
    if not browser:
        for stage, expected in REFRESH.items():
            results = refresh[stage] if rust else refresh[stage]["rows"]
            require(sorted(results), sorted(expected), f"{profile} OAuth {stage} terminals")
            if not rust:
                require(refresh[stage]["loads"], all_loads, f"{profile} OAuth {stage} reuses load")
        wire |= {"refresh-first": [200], "refresh-recover": [503, 200]}
    check_wire(observation["wire"], wire, profile)
    return outcomes


def pair(typescript, native, profile, observed=True):
    rust = validate(native, "rust")
    pi = validate(typescript, profile, observed)
    require(pi, {key: rust[key] for key in pi}, f"{profile} comparable public stream outcomes")
    # Concurrent siblings may reach the server in any order. Compare the actual
    # body and chronological attempt sequence for each matching logical call.
    project = lambda rows: sorted((entry["id"], entry["attempt"], entry["path"],
                                   entry["status"], entry["body"]) for entry in rows)
    pi_wire = {entry["id"] for entry in typescript["wire"]}
    rust_wire = {entry["id"] for entry in native["wire"]}
    intersection = pi_wire & rust_wire
    require(project([entry for entry in typescript["wire"] if entry["id"] in intersection]),
            project([entry for entry in native["wire"] if entry["id"] in intersection]), f"{profile} paired wire")
    return {"matched_calls": sum(map(len, pi.values())),
            "matched_requests": sum(entry["id"] in intersection for entry in native["wire"])}
