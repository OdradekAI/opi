"""Grade repeatable OAuth traffic and process behavior against the Pi baseline."""

from __future__ import annotations

import argparse
from collections import Counter
from copy import deepcopy
import json
from pathlib import Path
import re
from urllib.parse import parse_qsl, urlsplit
import uuid
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash
from catalog.replay_openrouter_product import require
from auth.replay_standalone_oauth_providers import CASES, STAGES
from auth.standalone_oauth_provider_fixture import AUTHORIZATION, DEVICE, EXCHANGE, RADIUS_SCOPE


AUTH_HEADERS = (
    "accept", "authorization", "content-type", "copilot-integration-id", "editor-version",
    "editor-plugin-version", "x-github-api-version", "x-api-version",
)
GENERATED_QUERY = {"state", "code_challenge", "nonce", "ext_agent_host_id"}
GENERATED_BODY = {"state", "code_verifier"}
PKCE = re.compile(r"[A-Za-z0-9_-]{43}$")


def normalize_fields(fields, generated, provider):
    normalized = {name: "<generated>" if name in generated else value for name, value in fields.items()}
    if provider == "anthropic" and "redirect_uri" in normalized:
        redirect = urlsplit(normalized["redirect_uri"])
        if redirect.scheme == "http":
            require((redirect.hostname, redirect.path, bool(redirect.port)), ("localhost", "/callback", True),
                    "Anthropic preferred or ephemeral callback port")
            normalized["redirect_uri"] = "http://localhost:<port>/callback"
    return normalized


def normalized_request(row, provider, side):
    parsed = urlsplit(row["path"])
    query = dict(parse_qsl(parsed.query, keep_blank_values=True))
    require(len(query), len(parse_qsl(parsed.query, keep_blank_values=True)), "unique query keys")
    if "code_challenge" in query:
        require(bool(PKCE.fullmatch(query["code_challenge"])), True, "S256 challenge syntax")
        require(query["code_challenge_method"], "S256", "PKCE method")
        require(bool(query["state"]), True, "OAuth state")
    if "ext_agent_host_id" in query:
        host_id = query["ext_agent_host_id"]
        require(host_id.startswith("urn:uuid:"), True, "ChatGPT host ID format")
        require(uuid.UUID(host_id[9:]).version, 4, "ChatGPT UUID version")
        require(bool(query["nonce"]), True, "ChatGPT nonce")
    if provider == "openai-codex" and parsed.path == "/oauth/authorize":
        # Product identities stay scoped to the original clients.
        require(query.pop("originator"), "pi" if side == "pi" else "opi", "Codex client identity")
    headers = {name: row["headers"][name] for name in AUTH_HEADERS if name in row["headers"]}
    if row["headers"].get("user-agent", "").startswith("GitHubCopilotChat/"):
        headers["user-agent"] = row["headers"]["user-agent"]
    body = row["body"]
    if isinstance(body, dict):
        body = normalize_fields(body, GENERATED_BODY, provider)
    return {"route": [row["method"], row["host"], parsed.path], "status": row["status"],
            "query": normalize_fields(query, GENERATED_QUERY, provider),
            "headers": headers, "body": body}


def catalog_row(row, provider):
    return (row["method"], row["host"], urlsplit(row["path"]).path) in {
        ("GET", "pi.dev", f"/api/models/providers/{provider}"),
        ("GET", "radius.pi.dev", "/v1/config"),
    }


def contract(case, side, stage, trace):
    provider, method = CASES[case]
    succeeded = stage == "reopen-login"
    cancelled = stage.startswith("cancel-")
    require(trace["exit"], 0 if succeeded else 1, "exit result")
    require(trace["reopenedCredential"], stage != "cancel-before-save", "restart credential visibility")
    require(trace["connects"], trace["closed"], "CONNECT cleanup")
    require(trace["cancelReleased"], cancelled, "held request release")
    require(trace["launch"] is not None, method != "alternate", "launcher policy")
    require(trace["credential"] is not None, succeeded, "credential commit")

    rows = trace["requests"]
    after_save = [row for row in rows if catalog_row(row, provider)]
    require(len(after_save), int(succeeded and side == "pi"), "Pi post-save catalog scope")
    if after_save:
        require(rows[-1], after_save[0], "Pi catalog request occurs after OAuth")
        require(after_save[0]["status"], 200, "Pi catalog request succeeds")
    auth = [row for row in rows if not catalog_row(row, provider)]
    require(len(auth) > 0, True, "nonempty OAuth wire trace")
    require(sum(row["status"] == "held" for row in auth), int(cancelled), "held requests")
    if trace["launch"]:
        target = urlsplit(trace["launch"][-1])
        expected = target.path + ("?" + target.query if target.query else "")
        routed = [row for row in auth if row["headers"].get("user-agent") == "section131-fixture-browser"]
        require([(row["host"], row["method"], row["path"]) for row in routed],
                [(target.hostname, "GET", expected)], "fixture browser receives exact launcher target")
        require(trace["browserHttp"], 200, "browser target HTTP result")
    if method == "browser":
        require(trace["listenerReleased"], True, "loopback listener cleanup")
        expected_callback = 502 if provider == "radius" and not succeeded else 200
        require(trace["callback"], [{"status": expected_callback, "html": True}], "browser callback result")
    else:
        require((trace["listenerReleased"], trace["callback"]), (False, []), "no callback listener or page")

    credential = None
    if succeeded:
        credential = trace["credential"].copy()
        require(credential.pop("expires") > 0, True, "stored millisecond expiry")
        if provider == "radius":
            require(credential.get("scope"), RADIUS_SCOPE, "issued Radius scope retained in file")
        if provider == "github-copilot":
            require(credential.get("availableModelIds"), [], "Copilot empty model discovery")
            require(credential.get("availableClassifierModelIds"), [], "Copilot empty classifier discovery")
    if provider == "anthropic":
        authorization = next(row for row in auth if (row["host"], urlsplit(row["path"]).path) == AUTHORIZATION[provider])
        exchange = next(row for row in auth if (row["host"], row["path"]) == EXCHANGE[provider])
        state = dict(parse_qsl(urlsplit(authorization["path"]).query))["state"]
        require(exchange["body"]["state"], state, "Anthropic authorization and exchange state match")
        require(state == exchange["body"]["code_verifier"], side == "pi", "Anthropic retained independent Rust state")

    device = DEVICE.get(provider)
    if device and method != "browser":
        polls = [row for row in auth if row["host"] == device[0] and row["path"] == device[2]]
        expected_pending = {"openai-codex": 403, "github-copilot": 200}.get(provider, 400)
        require([row["status"] for row in polls],
                [expected_pending, 200] if succeeded else ["held" if cancelled else 400], "device poll outcomes")
    for row in auth:
        if row["method"] == "POST" and (row["host"], row["path"]) in {EXCHANGE["openai"], EXCHANGE["radius"]}:
            require(row["headers"].get("accept"), "application/json", "JSON token response requested")
    return {"wire": [normalized_request(row, provider, side) for row in auth if row["headers"].get(
        "user-agent") != "section131-fixture-browser"],
        "browser": [normalized_request(row, provider, side) for row in auth if row["headers"].get(
            "user-agent") == "section131-fixture-browser"], "credential": credential}


def negative_controls(cases):
    mutations = {
        "token-accept": ("openai-browser", "reopen-login", lambda x: next(
            row for row in x["requests"] if row["method"] == "POST")["headers"].update(accept="*/*")),
        "launcher-target": ("openai-browser", "reopen-login", lambda x: x["launch"].__setitem__(-1, "https://example.invalid/")),
        "callback-cleanup": ("radius-browser", "cancel-with-saved", lambda x: x.update(listenerReleased=False)),
        "tunnel-cleanup": ("codex-device", "cancel-before-save", lambda x: x.update(closed=x["closed"] - 1)),
        "post-cancel-reopen": ("meta-device", "cancel-with-saved", lambda x: x.update(reopenedCredential=False)),
        "radius-scope": ("radius-device", "reopen-login", lambda x: x["credential"].pop("scope")),
    }
    caught = []
    for name, (case, stage, mutate) in mutations.items():
        trace = deepcopy(cases[case]["rust"][stage])
        mutate(trace)
        try:
            contract(case, "rust", stage, trace)
        except ValueError:
            caught.append(name)
        else:
            raise AssertionError(f"accepted negative control {name}")
    return caught


def grade(root):
    summary = {"runs": {}, "runsSha256": {}, "counts": Counter()}
    for layout in ("bare", "release"):
        baseline = {}
        for phase in ("base", "pair"):
            for round_number in range(1, 4):
                run = f"{phase}-{layout}-{round_number}"
                path = root / run / "run.json"
                result = json.loads(path.read_bytes())
                require(result["layout"], layout, "executable layout")
                require(set(result["cases"]), set(CASES), "provider/method coverage")
                if phase == "pair":
                    require(bool(result["rustReopen"]), True, "external Rust SDK reader bound")
                summary["runsSha256"][run] = file_hash(path)
                summary["runs"][run] = {key: result[key] for key in ("pi", "rust", "rustReopen", "launcher")}
                for name, pair in result["cases"].items():
                    require(set(pair), {"pi", "rust"} if phase == "pair" else {"pi"}, "run parity sides")
                    for side, stages in pair.items():
                        require(set(stages), set(STAGES), "scenario coverage")
                        for stage, case in stages.items():
                            key = (name, stage)
                            observed = contract(name, side, stage, case)
                            if phase == "base" and round_number == 1:
                                baseline[key] = observed
                            require(observed, baseline[key], f"{run} {side} {name} {stage}")
                            count = f"{phase}:{side}"
                            summary["counts"][count + ":logins"] += 1
                            summary["counts"][count + ":https"] += len(case["requests"])
                            summary["counts"][count + ":launches"] += case["launch"] is not None
                            summary["counts"][count + ":reopens"] += 1
                if phase == "pair" and round_number == 1:
                    summary.setdefault("negativeControls", {})[layout] = negative_controls(result["cases"])
    return summary


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    args.output.write_text(json.dumps(grade(args.root), indent=2) + "\n", encoding="utf-8")
