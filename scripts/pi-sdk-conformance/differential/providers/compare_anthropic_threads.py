"""Compare public results, callbacks, and the complete Anthropic Messages wire body."""
from copy import deepcopy
import json
from pathlib import Path

from common import REPO_ROOT


THREAD_FIXTURE = REPO_ROOT / "crates/opi-ai/tests/data/pi-1.6.1-anthropic-threads.json"
THREAD_CASES = json.loads(THREAD_FIXTURE.read_text(encoding="utf-8"))
BETA = "message-threads-2026-08-12"


def compare_anthropic_threads(case, pi, rust):
    pi, rust = deepcopy(pi), deepcopy(rust)
    unexpected, retained = [], []

    def equal(label, actual, expected):
        if actual != expected:
            unexpected.append(label)

    calls = THREAD_CASES[case]["calls"]
    for side, observation in (("Pi", pi), ("Rust", rust)):
        equal(side + ".call.count", len(observation["calls"]), len(calls))
    for index, (p, r) in enumerate(zip(pi["calls"], rust["calls"])):
        clear = r.pop("private_error")
        equal(f"Rust.call.{index}.redaction", clear, False)
        if p.pop("private_error") and not clear:
            retained.append(f"call.{index}.provider-error-redaction")

    policy = THREAD_CASES[case].get("retained")
    if policy in ("exact-host-inference", "empty-session-guard"):
        if len(pi["requests"]) != 2 or len(rust["requests"]) != 2:
            unexpected.append("eligibility.request.count")
        else:
            p0, p1 = pi["requests"]
            r0, r1 = rust["requests"]
            equal("Pi.first.thread", p0["body"].pop("thread", None), {"type": "create"})
            equal("Pi.second.thread", p1["body"].pop("thread", None),
                  {"type": "continue", "previous_message_id": "msg_1_1"})
            equal("Pi.second.suffix", p1["body"]["messages"], r1["body"]["messages"][-1:])
            p1["body"]["messages"] = r1["body"]["messages"]
            for field in ("system", "tools"):
                equal(f"Pi.continued.{field}", field in p1["body"], False)
                p1["body"][field] = p0["body"][field]
            for i, (p, r) in enumerate(zip(pi["requests"], rust["requests"])):
                equal(f"Pi.request.{i}.beta", p["beta"], BETA)
                equal(f"Rust.request.{i}.beta", r["beta"], None)
                equal(f"Rust.request.{i}.thread", "thread" in r["body"], False)
                equal(f"Pi.call.{i}.payload", pi["calls"][i]["hooks"][0],
                      ["payload", 2 * i + 1, [BETA], False])
                p["beta"] = None
                pi["calls"][i]["hooks"][0][2] = None
            retained.append(policy)
    elif policy == "single-retry-budget":
        if (len(pi["requests"]), len(rust["requests"])) != (5, 4):
            unexpected.append("budget.request.count")
        else:
            equal("Pi.retried-full-resend", pi["requests"].pop(), rust["requests"][-1])
            p, r = pi["calls"][1], rust["calls"][1]
            equal("Pi.budget.extra-response", p["hooks"].pop(), ["response", 200])
            fields = ("stop", "text", "id")
            equal("Pi.budget.result", [p[k] for k in fields], ["stop", "answer 2", "msg_2_4"])
            equal("Rust.budget.result", [r[k] for k in fields], ["error", "", None])
            for key in fields:
                p[key] = r[key]
            retained.append(policy)

    for surface in ("requests", "calls"):
        equal(f"{surface}.count", len(pi[surface]), len(rust[surface]))
        for i, (p, r) in enumerate(zip(pi[surface], rust[surface])):
            for field in p.keys() | r.keys():
                equal(f"{surface}.{i}.{field}", p.get(field), r.get(field))
    return sorted(set(unexpected)), retained
