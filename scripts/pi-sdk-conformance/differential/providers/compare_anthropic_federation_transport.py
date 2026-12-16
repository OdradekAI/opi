"""Compare the federation grant boundary, request sequence and TLS negotiation."""

import json

from common import REPO_ROOT


TRANSPORT_FIXTURE = REPO_ROOT / "crates/opi-ai/tests/data/pi-1.6.1-anthropic-federation-transport.json"
TRANSPORT_CASES = {
    name: spec
    for group in json.loads(TRANSPORT_FIXTURE.read_text(encoding="utf-8")).values()
    for name, spec in group.items()
}
FINAL_EVENTS = [["start"], ["text_start"], ["text_delta", 0, "Hello"], ["text_end"], ["done"]]
GRANT_BETA = "oauth-2025-04-20,oidc-federation-2026-04-01"


def expected_wire(spec, source):
    if source == "Pi" and "piWire" in spec:
        return spec["piWire"]
    if "wire" in spec:
        return spec["wire"]
    hops = spec["repeat"]
    wire = [f"source:POST:{index}" for index in range(min(hops, 20) + 1)]
    if hops == 20:
        wire.append("source:POST:messages")
    return wire


def compare_transport(name, pi, rust):
    spec = TRANSPORT_CASES[name]
    unexpected, retained = [], []

    def equal(label, actual, expected):
        if actual != expected:
            unexpected.append(label)

    for source, observed in (("Pi", pi), ("Rust", rust)):
        wire = expected_wire(spec, source)
        calls = observed["calls"]
        requests = observed["requests"]
        connected = set(step.split(":")[0] for step in wire)
        if not spec.get("userinfo"):
            connected.add("source")
        equal(f"{source}.connected-peers", observed["connections"], sorted(connected))
        equal(f"{source}.clienthello-alpn", observed["alpn_offered"],
              [["http/1.1"]] if "tls" in spec else [])
        equal(f"{source}.wire-sequence", [row["send"] for row in requests], wire)
        for index, (row, send) in enumerate(zip(requests, wire)):
            check_request(equal, f"{source}.wire.{index}", name, spec, row, send)

        failure = spec.get("failure")
        if source == "Pi":
            if "piWire" in spec:
                failure = None
            elif failure in ("redirect", "endpoint"):
                failure = "reach"
        ok = failure is None
        equal(f"{source}.logical-calls", len(calls), spec.get("calls", 1))
        for index, call in enumerate(calls):
            label = f"{source}.call.{index}"
            equal(f"{label}.terminal", (call["stop"], call["text"], call["id"], call["events"]),
                  ("stop", "Hello", "msg_fixture", FINAL_EVENTS) if ok else ("error", "", None, [["error"]]))
            equal(f"{label}.hooks", call["hooks"],
                  ["payload", *spec.get("modelStatuses", [200])] if ok else ["payload"])
            equal(f"{label}.failure", call["failure"], failure)
            equal(f"{label}.grant-response-id", call["grant_id"], isinstance(failure, int))
            exposes_fixture = source == "Pi" and bool(spec.get("grantStatus") or spec.get("userinfo"))
            equal(f"{label}.diagnostic-redaction", call["private_error"], exposes_fixture)
            if source == "Rust":
                kind = None if ok else "config" if failure == "endpoint" else "auth"
                equal(f"{label}.kind", call["kind"], kind)

    if "piWire" in spec:
        label = "explicit-redirect-policy" if "limit" in spec else "origin-bound-grant"
        retained.append(label)
    if spec.get("failure") in ("redirect", "endpoint") and "piWire" not in spec:
        retained.append("redacted-endpoint-or-redirect-diagnostic")
    if spec.get("grantStatus") or spec.get("userinfo"):
        retained.append("redacted-credential-material")
    return unexpected, retained


def check_request(equal, label, name, spec, row, send):
    peer, method, route = send.split(":")
    model = route == "messages"
    post = method == "POST"
    tls = peer == "source" and "tls" in spec
    if model:
        query = "beta=true"
    elif name == "relative_query" and route == "1":
        query = "source=relative"
    else:
        query = None
    expected = {
        "route": route, "query": query, "protocol": "HTTP/1.1",
        "alpn": "http/1.1" if tls else None, "grant_body": post and not model,
        "assertion_arrived": post and not model, "empty_body": not post,
        "content_type": "application/json" if post else None,
        "beta": "oauth-2025-04-20" if model else GRANT_BETA,
        "version": "2023-06-01" if model else None,
        "ua": None if model else "Anthropic/JS 0.129.0",
        "auth": "federated" if model else None, "api_key": False, "referrer": False,
        "model_header": "model" if model and "retry" not in spec else None,
        "call_header": "call" if model else None,
    }
    for key, value in expected.items():
        equal(f"{label}.{key}", row[key], value)
