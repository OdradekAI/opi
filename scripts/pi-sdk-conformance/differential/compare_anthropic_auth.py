"""Check the Anthropic grant and Messages traces captured by the same peer."""

import json

from common import REPO_ROOT


AUTH_FIXTURE = REPO_ROOT / "crates/opi-ai/tests/data/pi-1.6.1-anthropic-auth-wire.json"
AUTH_CASES = json.loads(AUTH_FIXTURE.read_text(encoding="utf-8"))
OAUTH = "oauth-2025-04-20"
SUBSCRIPTION = ["claude-code-20250219", OAUTH]
RAW_EVENTS = ["message_start", "content_block_start", "content_block_delta", "content_block_stop",
              "message_delta", "message_stop"]
SELECTOR_FIELDS = ("user_profile_id", "workspace_id")
OUTPUT_FIELDS = ("output_format", "output_config")


def compare_anthropic_auth(name, pi, rust):
    spec = AUTH_CASES[name]
    differences, retained = [], []

    def equal(label, actual, expected):
        if actual != expected:
            differences.append(label)

    subscription = spec["auth"] == "subscription"
    observes_selectors = "messagesPayload" in spec
    observed_betas = SUBSCRIPTION[:] if subscription else []
    if spec.get("toolInput") == "fine-grained":
        observed_betas.append("fine-grained-tool-streaming-2025-05-14")
    prefix = spec.get("basePath", "").rstrip("/")
    for source, trace in (("Pi", pi), ("Rust", rust)):
        protected_resolver = spec.get("rejectResolver", False) and source == "Rust"
        seq = [] if protected_resolver else expected_sends(spec)
        if spec.get("retryGeneration"):
            seq = [seq[0], *seq]
        equal(f"{source}.request.count", len(trace["requests"]), len(seq))
        equal(f"{source}.call.count", len(trace["calls"]), len(spec["calls"]))
        for index, (call, status) in enumerate(zip(trace["calls"], spec["calls"])):
            betas = spec["expectedPayload"][index] if "expectedPayload" in spec else observed_betas or None
            hooks = [["resolver"]] if spec.get("betaSources") and not spec.get("direct") else []
            if not protected_resolver:
                if "transformInput" in spec:
                    hooks.append(["headers", spec["transformInput"][index]])
                payload = ["payload", betas]
                if observes_selectors:
                    payload.append({})
                hooks.append(payload)
            compare_call(equal, f"{source}.call.{index}", call, 0 if protected_resolver else status,
                         spec, hooks, source, protected_resolver)
        message_index = 0
        for index, (sent, (operation, credential)) in enumerate(zip(trace["requests"], seq)):
            label = f"{source}.request.{index}"
            grant = operation == "grant"
            target = f"{prefix}/v1/oauth/token" if grant else f"{prefix}/v1/messages"
            equal(f"{label}.endpoint", (sent["method"], sent["path"], sent["query"], sent["host_matches_peer"]),
                  ("POST", target, None if grant else "beta=true", True))
            key = "fixture-key" if spec["auth"] == "key" else "absent"
            if spec.get("rejectResolver"):
                key = "other-fixture-key"
            equal(f"{label}.auth", (sent["authorization"], sent["api_key"]), (credential, key))
            equal(f"{label}.content-type", sent["content_type"], "application/json")
            captured_selectors = sent.get("selectors", None if observes_selectors else [None, None])
            if grant:
                equal(f"{label}.generation-selectors", captured_selectors, [None, None])
                equal(f"{label}.beta", sent["beta"], f"{OAUTH},oidc-federation-2026-04-01")
                equal(f"{label}.beta-count", sent["beta_count"], 1)
                equal(f"{label}.user-agent", sent["user_agent"], "Anthropic/JS 0.129.0")
                equal(f"{label}.generation-headers", [sent[k] for k in ("version", "app", "browser_access", "affinity")],
                      [None] * 4)
                body = {"grant_type": "urn:ietf:params:oauth:grant-type:jwt-bearer", "assertion": "fixture-assertion",
                        "federation_rule_id": "fixture-rule", "organization_id": "fixture-org"}
                if spec.get("optionalIds"):
                    body.update(service_account_id="fixture-service", workspace_id="fixture-workspace")
                equal(f"{label}.body", sent["body"], body)
            else:
                selectors = spec.get("wireSelectors", [])
                expected_selectors = selectors[message_index] if message_index < len(selectors) else [None, None]
                equal(f"{label}.selectors", captured_selectors, expected_selectors)
                equal(f"{label}.body-selectors-absent", any(field in sent["body"] for field in SELECTOR_FIELDS), False)
                if "wireOutput" in spec:
                    output = {key: sent["body"][key] for key in OUTPUT_FIELDS if key in sent["body"]}
                    equal(f"{label}.output", output, spec["wireOutput"][message_index])
                beta = spec.get("wireBeta")
                if isinstance(beta, list):
                    beta = beta[message_index]
                message_index += 1
                equal(f"{label}.beta", sent["beta"], beta)
                equal(f"{label}.beta-count", sent["beta_count"], int(beta is not None))
                equal(f"{label}.body-betas-absent", "betas" in sent["body"], False)
                if spec.get("betaSources") or observes_selectors:
                    equal(f"{label}.cache-opt-out", "cache_control" in json.dumps(sent["body"]), False)
                equal(f"{label}.version", sent["version"], "2023-06-01")
                equal(f"{label}.app", sent["app"], "cli" if subscription else None)
                if subscription:
                    equal(f"{label}.user-agent", sent["user_agent"],
                          spec.get("headers", {}).get("user-agent", "claude-cli/2.1.322"))
                    equal(f"{label}.browser-defaults", (sent["accept"], sent["browser_access"]), ("application/json", "true"))
                else:
                    equal(f"{label}.ordinary-identity", str(sent["user_agent"]).startswith("claude-cli/"), False)
                equal(f"{label}.affinity", sent["affinity"], "fixture-session" if spec.get("affinity") == "short" else None)
                equal(f"{label}.eager-tool", [tool.get("eager_input_streaming") for tool in sent["body"].get("tools", [])],
                      {"eager": [True], "fine-grained": [None]}.get(spec.get("toolInput"), []))
    for index, (a, b) in enumerate(zip(pi["requests"], rust["requests"])):
        equal(f"request.{index}.body", a["body"], b["body"])
        if a["path"].endswith("/messages") and not subscription:
            if any(a[k] != b[k] for k in ("user_agent", "accept", "browser_access")):
                retained.append(f"request.{index}.native-client-identity")
        elif a["path"].endswith("/oauth/token") and a["accept"] != b["accept"]:
            # The token provider sets no Accept header; Fetch and reqwest supply defaults.
            retained.append(f"request.{index}.transport-default-accept")
    for index, (a, b) in enumerate(zip(pi["calls"], rust["calls"])):
        if a["result"]["beta_in_error"] and not b["result"]["beta_in_error"]:
            retained.append(f"call.{index}.redacted-beta-input")
        if a["result"].get("selector_in_error") and not b["result"].get("selector_in_error"):
            retained.append(f"call.{index}.redacted-selector-input")
        if b["result"]["grant_id"] and not a["result"]["grant_id"]:
            retained.append(f"call.{index}.grant-response-id-in-diagnostic")
    if spec.get("rejectResolver") and not differences:
        retained.append("credential.resolver-cannot-replace-managed-key")
    return differences, retained


def expected_sends(spec):
    statuses = spec["calls"]
    if spec["auth"] != "federation":
        auth = {"key": "absent", "header": "header-owned", "subscription": "subscription"}[spec["auth"]]
        return [("generate", auth) for status in statuses if status]
    if not spec.get("grants"):
        return []
    if spec.get("recoverGrant"):
        return [("grant", "absent"), ("grant", "absent"), ("generate", "federated-2")]
    if spec.get("denyGeneration") is not None:
        return [("grant", "absent"), ("generate", "federated-1"), ("generate", "federated-1"),
                ("grant", "absent"), ("generate", "federated-2")]
    return [("grant", "absent"), *[("generate", "federated-1") for status in statuses if status]]


def compare_call(equal, label, call, status, spec, hooks, source, protected_resolver):
    result = call["result"]
    if "wireOutput" in spec:
        equal(f"{label}.output-format-conflict", result.get("format_conflict"), status == 0)
        equal(f"{label}.output-format-redacted", result.get("format_in_error"), False)
    if spec.get("retryGeneration"):
        hooks.append(["response", 503, "rejected"])
    if status:
        hooks.append(["response", status, "accepted" if status == 200 else "rejected"])
    equal(f"{label}.hooks", call["hooks"][:len(hooks)], hooks)
    if status == 200:
        equal(f"{label}.raw", call["hooks"][len(hooks):], [["raw", event] for event in RAW_EVENTS])
        equal(f"{label}.events", call["events"], [["start"], ["text_start"], ["text_delta", 0, "Hello"], ["text_end"], ["done"]])
        equal(f"{label}.result", (result["stop"], result["text"], result["id"], result["has_error"]),
              ("stop", "Hello", "msg_fixture", False))
    else:
        equal(f"{label}.no-raw", call["hooks"][len(hooks):], [])
        equal(f"{label}.events", call["events"], [["error"]])
        equal(f"{label}.result", (result["stop"], result["text"], result["id"], result["has_error"]),
              ("error", "", None, True))
        equal(f"{label}.secret-redacted", result["secret_in_error"], False)
        if source == "Rust":
            kind = ("request" if protected_resolver else
                    {"endpoint": "config", "header": "request", "output-format": "request"}
                    .get(spec.get("failure"), "auth"))
            equal(f"{label}.error-kind", result["kind"], kind)
            equal(f"{label}.beta-redacted", result["beta_in_error"], False)
            equal(f"{label}.selector-redacted",
                  result.get("selector_in_error", None if "messagesPayload" in spec else False), False)
        if spec.get("failure") == "endpoint":
            equal(f"{label}.endpoint-protected", result["blocked_endpoint"], True)
        if spec.get("failure") == "grant" and (source == "Rust" or spec.get("grantStatus")):
            equal(f"{label}.grant-id", result["grant_id"], True)
        if spec.get("grantStatus"):
            equal(f"{label}.grant-status", result["grant_status"], spec["grantStatus"])
