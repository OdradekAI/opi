"""Check repeated baselines and paired standalone OAuth observations."""

from __future__ import annotations

import argparse
from collections import Counter
import json
import re
from pathlib import Path
import sys
from urllib.parse import parse_qs, urlsplit

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash
from catalog.replay_openrouter_product import (
    ACCOUNT, CHAT, FAST, NATIVE, PUBLIC, TOKEN,
    Reply, account_reply, grade_exchange, grade_wire, key, require, shard, turn_reply,
)
from catalog.replay_remote_catalog import write
from auth.replay_standalone_oauth import (
    ACCESS, APPROVE, AUTHORITIES, CASES, DEVICE, DEVICE_CASES, DEVICE_CHAT, DEVICE_CODE,
    DEVICE_PROMPT, KIMI_CATALOG, KIMI_CLIENT_ID, KIMI_MODEL, KIMI_USER_FLOW,
    OAUTH_REGISTRARS, POLL, POLL_CODE,
)


RESULT = {"roles": ["user", "assistant"], "text": "ready", "stop": "stop",
          "response_id": "fixture-chat", "usage": [2, 1, 3]}
MODEL_EVENTS = {
    "pi": ["agent_start", "turn_start", "message_start", "message_end", "message_start", "message_end",
           "message_start", "message_update", "message_update", "message_update",
           "message_end", "turn_end", "agent_end", "agent_settled"],
    "rust": ["AgentStart", "TurnStart", "MessageStart", "MessageUpdate", "MessageEnd", "TurnEnd", "AgentEnd"],
}
DEVICE_TURN = {
    "pi": ["session", *MODEL_EVENTS["pi"]],
    "rust": ["session_header", "StartupDiagnostics", *MODEL_EVENTS["rust"], "session_summary"],
}
OPENROUTER_TURN = {
    "pi": ["response", *MODEL_EVENTS["pi"]],
    "rust": ["response", *MODEL_EVENTS["rust"], "run_summary"],
}


def tunnels(runtime, observed):
    expected = [AUTHORITIES[path] for row in observed["wire"]
                if (path := urlsplit(row["path"]).path) in AUTHORITIES] if runtime == "pi" else []
    require(observed["connects"], expected, "allowlisted origins in connection order")
    require(Counter(observed["closedTunnels"]), Counter(expected), "all CONNECT tunnels close")


def openrouter_wire(case, runtime):
    session = [shard(), account_reply()]
    login = [Reply(TOKEN, hold="exchange"), shard(), account_reply(hold="after-login")]
    chat_a = turn_reply(runtime, model=FAST)
    chat_b = turn_reply(runtime, model=FAST, account="b", cap=700)
    reopen_b = [shard(), account_reply("b"), chat_b]
    if case == "login":
        if runtime == "rust":
            login.append(chat_a)
        return login, [chat_a]
    if case == "callback-denied":
        return [], reopen_b
    if case == "login-rejected":
        return [Reply(TOKEN, 403, hold="exchange")], reopen_b
    if case == "cancel-listener":
        return [], []
    if case == "cancel-exchange":
        return [Reply(TOKEN, hold="exchange")], []
    if case == "cancel-after-login":
        return [*login, *session, chat_a], []
    raise ValueError(f"Unknown OpenRouter scenario: {case}")


def grade_openrouter(case, runtime, observed, version):
    initial, reopen = openrouter_wire(case, runtime)
    require(observed["nativeRequestCount"], len(initial), "requests in the original login scenario")
    expected = initial + reopen
    rows = observed["wire"]
    grade_wire(runtime, rows, expected, pi_version=version)
    require([row["hold"] for row in rows], [reply.hold for reply in expected], "OpenRouter request holds")
    if rows and rows[0]["path"] == TOKEN:
        grade_exchange(rows[0], observed["challenge"])

    require(observed["strayCallback"], 404, "callback mismatch is rejected")
    require(observed["portClosed"], True, "callback listener releases the port")
    callback = {
        "login": (200,), "callback-denied": (400,), "login-rejected": (502,),
        "cancel-listener": (None,), "cancel-exchange": (502, "closed") if runtime == "pi" else ("closed",),
        "cancel-after-login": (200,),
    }[case]
    require(observed["callback"] in callback, True, "browser callback status")
    login_ok = case in ("login", "cancel-after-login")
    require(observed["loginExit"], 0 if login_ok or runtime == "rust" else 1, "OpenRouter terminal exit")
    release = {"cancel-exchange": ["exchange"], "cancel-after-login": ["after-login"]}.get(case, [])
    require(observed["released"], release, "OpenRouter cancellation release")

    first_turn = observed["reopened"]
    if case in ("login", "cancel-after-login", "callback-denied", "login-rejected"):
        require(first_turn["events"], OPENROUTER_TURN[runtime], "OpenRouter first turn event order")
        require(first_turn["result"], RESULT, "OpenRouter first turn result, history and usage")
    else:
        require(first_turn, None, "no resumed turn without a usable account")
    if login_ok:
        cache = sorted(row["chat"] for row in observed["cache"].values())
        require(cache, [[FAST, NATIVE]], "account catalog survives restarts")
    tunnels(runtime, observed)
    return {"requests": len(rows), "callback": observed["callback"], "exit": observed["loginExit"],
            "released": release, "tunnels": len(observed["connects"]),
            "firstTurn": first_turn["result"] if first_turn else None}


def grade_device(case, runtime, observed, system, version):
    pending = [("POST", DEVICE, 200, None), ("POST", POLL, 400, None),
               ("GET", APPROVE, 200, None), ("POST", POLL, 200, "accepted-device-poll")]
    if runtime == "pi":
        pending.append(("GET", KIMI_CATALOG, 200, "device-catalog"))
    expected = {
        "device-pending": pending,
        "device-denied": [("POST", DEVICE, 200, None), ("POST", POLL, 400, None)],
        "device-cancel": [("POST", DEVICE, 200, None), ("POST", POLL, 200, "cancelled-device-poll"), *pending],
    }[case] + [("POST", DEVICE_CHAT, 200, None)]
    rows = observed["wire"]
    require([(row["method"], urlsplit(row["path"]).path, row["status"], row["hold"]) for row in rows],
            expected, "device requests, poll statuses and held responses")
    credential = ACCESS + ("-prior" if case == "device-denied" else "")
    for row in rows:
        url, h = urlsplit(row["path"]), row["headers"]
        require((h.get("cookie"), h.get("x-api-key")), (None, None), "no additional account credential")
        require(h.get("authorization"), f"Bearer {credential}" if url.path == DEVICE_CHAT else None,
                "model uses the committed device account exclusively")
        query = {}
        if url.path == APPROVE:
            query = {"user_code": [DEVICE_CODE]}
        elif url.path == KIMI_CATALOG:
            query = {"types": ["chat,image,classifier"]}
            require(h["user-agent"].startswith(f"pi/{version} "), True, "Kimi public catalog client version")
        require(parse_qs(url.query), query, "device request query")
        if url.path in (DEVICE, POLL):
            form = {"client_id": [KIMI_CLIENT_ID]}
            if url.path == POLL:
                form |= {"device_code": [POLL_CODE], "grant_type": [KIMI_USER_FLOW]}
            require((h["content-type"], h["accept"], row["body"]),
                    ("application/x-www-form-urlencoded", "application/json", form), "device request form")
        if url.path == DEVICE_CHAT:
            body = row["body"]
            roles = [msg["role"] for msg in body["messages"]]
            user = body["messages"][-1]["content"]
            if not isinstance(user, str):
                user = "".join(part["text"] for part in user if part["type"] == "text")
            cap_field = "max_tokens" if runtime == "pi" else "max_completion_tokens"
            require((body["model"], body["stream"], roles, user, body[cap_field]),
                    (KIMI_MODEL, True, ["system", "user"], DEVICE_PROMPT, 32768), "first device model request")

    expected_exit = {"Windows": 3221225786, "Linux": -2}[system] if runtime == "rust" else 1
    statuses = {
        "device-pending": [(0, True, False, False, False, True)],
        "device-denied": [(1, False, True, False, True, True)],
        "device-cancel": [(expected_exit, False, False, runtime == "pi", False, runtime == "pi"),
                          (0, True, False, False, runtime == "pi", True)],
    }[case]
    fields = ("exit", "success", "denied", "cancel_reported", "prior_file", "result_file")
    require([tuple(row[k] for k in fields) for row in observed["logins"]], statuses, "device command outcomes")
    release = ["cancelled-device-poll"] if case == "device-cancel" else []
    require(observed["released"], release, "device poll releases after cancellation")
    require(observed["model"]["credential"], credential, "device first model account read from the saved file")
    require(observed["model"]["events"], DEVICE_TURN[runtime], "device model event order")
    require(observed["model"]["result"], RESULT, "device model result, history and usage")
    tunnels(runtime, observed)
    return {"requests": len(rows), "logins": [list(status) for status in statuses],
            "released": release, "tunnels": len(observed["connects"]), "firstTurn": RESULT}


def load(path):
    return json.loads(path.read_bytes())


def reference_programs(cli, product):
    # Full CLI manifests use platform.platform(), product runs use platform.system().
    require(product["platform"] in ("Windows", "Linux"), True, "supported reference platform")
    require(isinstance(cli["platform"], str) and cli["platform"].partition("-")[0] == product["platform"],
            True, "same reference platform")
    references = {"pi": cli["piRelease"]["binarySha256"], "product": cli["rustAfterSha256"],
                  "rpc": product["rust"]["rpc"], "tty": product["rust"]["tty"]}
    for kind, digest in references.items():
        if not isinstance(digest, str) or not re.fullmatch("[a-f0-9]{64}", digest):
            raise ValueError(f"invalid reference digest for {kind}")
    return references


def compare(root: Path, rounds: int, cli_report: Path, product_report: Path):
    require(rounds >= 3, True, "minimum independent baseline and paired rounds")
    cli, product = load(cli_report), load(product_report)
    references = reference_programs(cli, product)
    identity = {}
    layout_results = {}
    totals = Counter()
    runs = {}
    accepted = {}
    for layout, expected_version in (("bare", "0.0.0"), ("release", "1.6.1")):
        outcomes = {}
        for phase, runtimes in (("base", ["pi"]), ("pair", ["pi", "rust"])):
            for index in range(1, rounds + 1):
                run = f"{phase}-{layout}-{index}"
                path = root / run / "report.json"
                doc = load(path)
                system = doc["platform"]
                require(system, product["platform"], "reference platform")
                require(doc["layout"], layout, "report layout")
                require(doc["cli"], {"version": expected_version,
                                     "recognized_noninteractive": dict.fromkeys(OAUTH_REGISTRARS, 1)},
                        "standalone executable identity and CLI launch boundary")
                pi = doc["pi"]
                require(pi["sha256"], references["pi"], "reference Pi artifact")
                pi_identity = {k: pi[k] for k in ("sha256", "programs_sha256")}
                require(pi_identity, identity.setdefault("pi", pi_identity), "stable Pi identity across rounds")
                require(system, identity.setdefault("platform", system), "same host across rounds")
                if phase == "pair":
                    rust = {kind: meta["sha256"] for kind, meta in doc["rust"].items()}
                    require(sorted(rust), ["ai", "product", "rpc", "tty"], "all Rust release consumers")
                    for kind in ("product", "rpc", "tty"):
                        require(rust[kind], references[kind], f"reference {kind}")
                    require(rust, identity.setdefault("rust", rust), "stable Rust identity across rounds")

                require(list(doc["scenarios"]), list(CASES), "exact ordered scenario population")
                for case, sides in doc["scenarios"].items():
                    require(list(sides), runtimes, "exact report sides")
                    for runtime, observed in sides.items():
                        if case in DEVICE_CASES:
                            result = grade_device(case, runtime, observed, system, expected_version)
                        else:
                            result = grade_openrouter(case, runtime, observed, expected_version)
                        if case == "cancel-exchange":
                            accepted.setdefault(f"{layout}/{runtime}", set()).add(result.pop("callback"))
                        totals[f"{phase}_{runtime}_requests"] += result["requests"]
                        totals[f"{phase}_{runtime}_tunnels"] += result["tunnels"]
                        stable = f"{case}/{runtime}"
                        require(result, outcomes.setdefault(stable, result), f"repeatable result {run}/{stable}")
                runs[run] = file_hash(path)
        layout_results[layout] = outcomes
    require(layout_results["release"], layout_results["bare"], "same OAuth contracts in both release layouts")
    return {"identity": identity, "rounds": rounds, "runs": runs, "totals": dict(totals),
            "pairedScenarios": rounds * 2 * len(CASES), "projection": layout_results["release"],
            "interrupted_browser_observations": {k: sorted(v, key=str) for k, v in accepted.items()}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input", type=Path, required=True)
    parser.add_argument("--cli-report", type=Path, required=True)
    parser.add_argument("--product-report", type=Path, required=True)
    parser.add_argument("--rounds", type=int, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    try:
        compared = compare(args.input, args.rounds, args.cli_report, args.product_report)
        write(args.output, compared)
        print(f"PASS {compared['pairedScenarios']} standalone OAuth scenario pairs")
        return 0
    except (OSError, ValueError, KeyError) as exc:
        print(f"Standalone OAuth comparison rejected: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
