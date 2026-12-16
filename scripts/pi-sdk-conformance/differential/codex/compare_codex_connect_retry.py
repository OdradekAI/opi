#!/usr/bin/env python3
"""Grade Codex request and cancellation traces on the HTTPS CONNECT seam."""

import argparse
import copy
import json
from collections import Counter, defaultdict
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash
from codex.compare_codex_continuation import check_side
from codex.replay_codex_continuation import SUITES
from codex.replay_codex_transport import write_json


AUTHORITY = "chatgpt.com:443"
ENDPOINT = "/backend-api/codex/responses"
CLOSES = {"client-close", "origin-close"}


def check_tunnels(check, name, steps, data, side):
    events = data["proxyEvents"]
    check([event["at"] for event in events], sorted(event["at"] for event in events), "proxy event chronology")
    by_tunnel = defaultdict(list)
    for event in events:
        by_tunnel[event["tunnel"]].append(event)

    opened = []
    closed_at = {}
    refused = []
    for tunnel, trail in by_tunnel.items():
        connect = trail[0]
        check([connect.get(key) for key in ("event", "method", "authority", "originCredentialsAtProxy")],
              ["connect", "CONNECT", AUTHORITY, False], "CONNECT destination and credential boundary")
        check(connect.get("host"), "chatgpt.com" if side == "pi" else AUTHORITY, "CONNECT Host at default HTTPS port")
        lifecycle = [event["event"] for event in trail]
        if "refused" in lifecycle:
            check(lifecycle, ["connect", "refused", "client-close"], "CONNECT refusal before origin socket")
            check(trail[1]["status"], 503, "proxy-level refusal status")
            refused.append(trail[1])
        else:
            check(lifecycle[:2], ["connect", "established"], "one established tunnel per accepted CONNECT")
            check(Counter(lifecycle[2:]), Counter(CLOSES), "both TCP legs closed exactly once")
        if "established" in lifecycle:
            start = trail[lifecycle.index("established")]
            check(start["status"], 200, "CONNECT accepted")
            check(start["step"], connect["step"], "CONNECT and TLS start belong to same call")
            check(connect["at"] <= start["at"], True, "CONNECT precedes establishment")
            opened.append(start)
        closed_at[tunnel] = {event["event"]: event["at"] for event in trail if event["event"] in CLOSES}

    refusal_steps = [step["step"] for step in steps if step.get("proxy_refusal")]
    check([event["step"] for event in refused], refusal_steps, "exact proxy-level refusal inventory")
    if refusal_steps:
        check(bool(refused and opened and refused[0]["at"] < opened[0]["at"]), True,
              "CONNECT refusal precedes first tunneled SSE send")

    used_tunnels = []
    connections = {}
    for step in steps:
        label = step["step"]
        row = data["calls"][label]
        if step.get("op") == "cleanup":
            check([q for q in events if q["event"] == "connect" and q["step"] == label], [],
                  "targeted cleanup opens no CONNECT")
            continue
        requests = row["requests"]
        send_times = [q["at"] for q in requests]
        check(send_times, sorted(send_times), f"{label} wire sends ordered")
        check(all(at < row["resultAt"] for at in send_times), True, f"{label} no late requests after result")
        check([q for q in events if q["event"] == "connect" and row["resultAt"] < q["at"] <= row["observedUntil"]],
              [], f"{label} no late CONNECT after result")
        check(any(q["tunnel"] for q in opened if q["step"] == label),
              any(q["kind"] != "create" for q in requests), f"{label} only actual HTTPS/Upgrade opens CONNECT")
        for request in requests:
            port = request["originPort"]
            if request["kind"] == "create":
                source = connections.get(request["connection"], {})
                check(port, source.get("originPort"),
                      f"{label} create travels in its upgraded TLS socket")
                closes = closed_at.get(source.get("tunnel"), {}).values()
                check(bool(source and source["at"] < request["at"] < min(closes, default=float("inf"))), True,
                      f"{label} create precedes release of the upgraded tunnel")
                continue
            match = [q for q in opened if q["originPort"] == port and q["at"] <= request["at"]
                     and request["at"] < min(closed_at[q["tunnel"]].values(), default=float("inf"))]
            check(len(match), 1, f"{label} maps physical {request['kind']} to an active CONNECT")
            if match:
                check(match[0]["step"], label, f"{label} CONNECT belongs to {request['kind']} that opened it")
                used_tunnels.append(match[0]["tunnel"])
            check((request["sni"], request["httpVersion"]), ("chatgpt.com", "1.1"), f"{label} origin SNI and HTTP")
            check(request["tls"] in ("TLSv1.2", "TLSv1.3"), True, f"{label} origin used TLS")
            check(request["headers"].get("host"), "chatgpt.com", f"{label} origin Host inside TLS")
            check("proxy-authorization" in request["headers"], False, f"{label} proxy credentials absent at origin")
            if request["kind"] == "post":
                check(request["at"] <= request["bodyReadAt"] < row["resultAt"], True,
                      f"{label} full POST read before public result")
            if match and request["kind"] == "upgrade" and request["status"] == 101:
                connections[request["connection"]] = match[0]

        if step.get("cancel"):
            cutoff = row["cutoff"]
            reopened = [q["at"] for q in events if q["event"] == "connect" and q["at"] > row["resultAt"]]
            check(cutoff["unreleased"], [], f"{label} cancel releases both tunnel legs before scoped cleanup")
            check(row["resultAt"] <= cutoff["at"] < min(reopened, default=float("inf")), True,
                  f"{label} cancellation sampled before reopening")
            relevant = [q["tunnel"] for q in opened if q["at"] < row["resultAt"]]
            check(bool(relevant) and all(
                set(closed_at[tunnel]) == CLOSES and max(closed_at[tunnel].values()) <= cutoff["at"]
                for tunnel in relevant), True, f"{label} physical cancellation cutoff")
            if step.get("observe_after_ms"):
                # Node's timer rounds to milliseconds. Acceptance is the
                # advertised retry deadline, not the extra test margin.
                retry_ms = int(step["sse"][0]["headers"]["retry-after-ms"])
                check(row["observedUntil"] - row["resultAt"] >= retry_ms, True,
                      f"{label} quiescent past the original retry deadline")
        order = row["result"]["order"]
        attempts = [i for i, part in enumerate(order) if part == "attempt:error"]
        check(len(attempts), 2 if side == "rust" and name == "explicit-sse" else 0,
              f"{label} prepared SDK intermediate errors")
        if attempts:
            check([order[i - 1] for i in attempts], ["response:429", "response:503"],
                  f"{label} each admitted attempt error follows its response")

    check(used_tunnels, [q["tunnel"] for q in opened], "no missing, extra or reordered tunnels for wire sends")
    cutoff = data["finalCutoff"]
    check(cutoff["unreleased"], [], "zero tunnels before final fixture teardown")
    check(cutoff["at"] >= max(row["observedUntil"] for row in data["calls"].values()), True,
          "final cutoff follows the completed calls")
    refused_ids = {event["tunnel"] for event in refused}
    check(all(set(points) == ({"client-close"} if tunnel in refused_ids else CLOSES)
              and max(points.values()) <= cutoff["at"] for tunnel, points in closed_at.items()),
          True, "all bilateral closes precede final teardown")
    check(any(q["event"] == "connect" and q["step"] == "final-cleanup" for q in events), False,
          "global cleanup opens no CONNECT")


def compare(trace, specs, pi_only=False):
    grade = {"assertions": 0, "failures": []}

    def record(actual, expected, label):
        grade["assertions"] += 1
        if actual != expected:
            grade["failures"].append({"label": label, "actual": repr(actual), "expected": repr(expected)})

    record(list(trace), list(specs), "scenario inventory")
    for name, steps in specs.items():
        record(set(trace.get(name, {})), {"pi"} if pi_only else {"pi", "rust"}, f"{name} runtimes")
        for side, data in trace.get(name, {}).items():
            def check(actual, expected, label):
                record(actual, expected, f"{name}/{side}/{label}")
            check_side(check, name, steps, data, side, endpoint=ENDPOINT)
            check_tunnels(check, name, steps, data, side)
    return grade


def negative_controls(trace, specs, pi_only):
    side = "pi" if pi_only else "rust"

    def data(value, name):
        return value[name][side]

    def call(value, name, step):
        return data(value, name)["calls"][step]

    def remove_close(value, leg):
        scenario = "cancel-fallback-headers"
        hold = next(q for q in call(value, scenario, "cancel")["requests"] if q.get("action") == "hold-headers")
        events = data(value, scenario)["proxyEvents"]
        tunnel = next(event["tunnel"] for event in events if event.get("originPort") == hold["originPort"])
        events.pop(next(i for i, event in enumerate(events) if event["tunnel"] == tunnel and event["event"] == leg))

    mutations = {
        "origin_credentials_at_connect": lambda t: data(t, "continuation-miss")["proxyEvents"][0]
            .update(originCredentialsAtProxy=True),
        "wrong_socket_for_upgrade": lambda t: call(t, "continuation-miss", "warm")["requests"][0].update(originPort=0),
        "continuation_after_rejection": lambda t: call(t, "continuation-miss", "follow")["requests"][-1]["body"]
            .update(previous_response_id="resp_warm"),
        "bad_first_post_history": lambda t: call(t, "limit-fallback-history", "follow")["requests"][-1]["body"]["input"].pop(0),
        "extra_retry": lambda t: call(t, "fallback-exhausted", "fault")["requests"]
            .append(call(t, "fallback-exhausted", "fault")["requests"][-1]),
        "early_terminal": lambda t: call(t, "cancel-fallback-start", "cancel")["result"]["order"].reverse(),
        "leaked_client_leg": lambda t: remove_close(t, "client-close"),
        "leaked_origin_leg": lambda t: remove_close(t, "origin-close"),
        "premature_cancel_cutoff": lambda t: call(t, "cancel-fallback-headers", "cancel")["cutoff"].update(at=0),
        "wrong_connect_refusal_status": lambda t: data(t, "proxy-refused-upgrade")["proxyEvents"][1].update(status=200),
        "shortened_backoff_observation": lambda t: call(t, "cancel-fallback-backoff", "cancel")
            .update(observedUntil=call(t, "cancel-fallback-backoff", "cancel")["resultAt"]),
    }
    for name, mutate in mutations.items():
        altered = copy.deepcopy(trace)
        mutate(altered)
        if not compare(altered, specs, pi_only)["failures"]:
            raise ValueError(f"negative control accepted: {name}")
    return list(mutations)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("replay", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--pi-only", action="store_true")
    parser.add_argument("--observe-only", action="store_true")
    args = parser.parse_args()
    report = json.loads((args.replay / "report.json").read_bytes())
    specs = json.loads((args.replay / "cases.json").read_bytes())
    if report["suite"] != "connect-retry" or bool(report["candidate"]) == args.pi_only:
        parser.error("expected a CONNECT capture for the selected runtimes")
    traces = report["rounds"]
    full_suite = specs == SUITES["connect-retry"]()
    if not args.observe_only and (not full_suite or len(traces) < 3):
        parser.error("formal comparison requires at least three full rounds")
    rounds, totals = {}, defaultdict(Counter)
    for row in traces:
        path = args.replay / row["trace"]
        if file_hash(path) != row["sha256"]:
            raise ValueError(f"trace changed after capture: {path}")
        trace = json.loads(path.read_bytes())
        grade = compare(trace, specs, args.pi_only)
        if full_suite and not grade["failures"]:
            grade["negativeControls"] = negative_controls(trace, specs, args.pi_only)
        rounds[path.name] = grade
        for sides in trace.values():
            for side, data in sides.items():
                totals[side].update(event["event"] for event in data["proxyEvents"])
                totals[side]["heldResponses"] += len(data["held"])
                for step in data["calls"].values():
                    result = step["result"]
                    if result and "order" in result:
                        totals[side]["calls"] += 1
                        totals[side]["cancellations"] += result["stop"] == "aborted"
                        totals[side]["events"] += sum(event.startswith("event:") for event in result["order"])
                    totals[side].update(q["kind"] for q in step["requests"])
    failures = sum(len(row["failures"]) for row in rounds.values())
    assertions = sum(row["assertions"] for row in rounds.values())
    controls = sum(len(row.get("negativeControls", [])) for row in rounds.values())
    write_json(args.output, {"rounds": rounds, "failures": failures, "assertions": assertions,
                             "rejectedMutations": controls, "counts": totals})
    print(f"{len(rounds)} rounds, {assertions} assertions, {failures} mismatches, {controls} rejected mutations")
    return int(bool(failures) and not args.observe_only)


if __name__ == "__main__":
    raise SystemExit(main())
