"""Grade shared traces and the documented Pi/Rust differences separately."""

from __future__ import annotations

from copy import deepcopy

from replay_telemetry import require


class Checks:
    def __init__(self):
        self.count = 0

    def __call__(self, actual, expected, description):
        require(actual, expected, description)
        self.count += 1


def grade(pi, rust, fixture):
    check = Checks()
    provider, api = fixture["provider"], fixture["api"]
    a, b = [model["id"] for model in fixture["models"]]
    handles = {model: [provider, model, api, fixture["pollAfterMs"]] for model in (a, b)}

    def result(model, stop, text="", calls=None, handle=None, diagnostic=None):
        return [provider, model, api, stop, text, calls or [], handle, diagnostic]

    def history(model, stop, text="", calls=None):
        return ["assistant", *result(model, stop, text, calls)[1:6]]

    def pending(model):
        return [["start", "done:deferred"], result(model, "deferred", handle=handles[model])]

    def error(model, stop, diagnostic):
        return [["error:" + stop], result(model, stop, diagnostic=diagnostic)]

    def ready(model, text):
        return [["start", "text_start", "text_delta", "text_end", "done:stop"], result(model, "stop", text)]

    def shared(name, exceptions=()):
        left = pi[name]
        right = rust[name]
        check(sorted(left), sorted(right), name + ": same observed fields")
        for field in left:
            if field not in exceptions:
                check(right[field], left[field], name + ": shared " + field)
        return left, right

    route, _ = shared("dispatch")
    check(route["catalog"], [[m["id"], api, m["maxTokens"]] for m in fixture["models"]], "published model metadata")
    check(route["submit"], [pending(a), pending(b)], "two submissions yield distinct exact routes")
    check(route["distinct"], True, "submission IDs are distinct")
    check(route["beforeFetch"], [[2, 0, 0, 0], 0], "no factory or fetch on submit")
    check(route["sameHandles"], [True, True], "positive and zero waits preserve original handle IDs")
    check(route["fetches"], [pending(b), pending(a), ready(b, "ready-" + b),
        ready(a, "ready-" + a), ready(b, "ready-" + b)], "isolated waits and reversed ready order")
    check(route["ready"], route["fetches"][-1][1], "promise/future agrees with cached ready stream")
    check(route["phases"], [[stage, 200, 0, model] for stage, model in
        [("submit-" + a, a), ("submit-" + b, b), *[(f"fetch-{i}", model)
         for i, model in enumerate((b, a, b, a, b))]]], "synthetic headers with no payload callback")
    check(route["factories"], [[m["id"], m["id"], m["maxTokens"], [["user", "input-" + m["id"]]],
        m["temperature"], m["limit"], "session-" + m["id"]] for m in reversed(fixture["models"])],
        "ready factory sees original submission input, options and route")
    check(route["stats"], [2, 6, 0, 0], "one backend dispatch per explicit submit or fetch")

    left, right = shared("cancellation", ("rejected", "afterForged", "phases", "stats"))
    check(left["started"], pending(b), "cancelling the submitter at SDK Start keeps committed handle")
    check(left["local"], error(a, "aborted", "other"), "pre-aborted local fetch has an abort terminal")
    check(left["found"], pending(a), "pre-aborted fetch does not spend the first status check")
    check(left["afterLocal"], ready(a, "ready-" + a), "local cancellation leaves original job redeemable")
    check(left["wrongLookup"], error(a, "error", "unknown"), "sibling identity cannot redeem a job")
    check(left["afterRemote"], error(b, "error", "cancelled-job"), "remote-cancelled handle cannot return ready")
    check(left["afterOtherCancel"], ready(a, "ready-" + a), "remote cancellation is isolated to one job")
    check(left["factories"], [a], "pending/cancelled jobs do not run their factory")
    check(left["rejected"], False, "Pi id-only cancellation accepts the edited handle")
    check(right["rejected"], True, "Rust rejects the edited handle")
    check(left["afterForged"], error(b, "error", "cancelled-job"), "Pi edited handle tombstones the original")
    check(right["afterForged"], pending(b), "Rust original handle still pending after rejected cancellation")
    check(left["phases"], [["sibling-lookup", 200, 0, a], ["sibling-cancel", 200, 0, a],
        ["cancel-b", 200, 0, b]], "Pi emits synthetic response for edited cancellation")
    check(right["phases"], [["sibling-lookup", 200, 0, a], ["cancel-b", 200, 0, b]],
        "Rust edited cancellation has no success callback")
    check(left["stats"], [2, 6, 4, 0], "Pi records every cancel including idempotent/unknown")
    check(right["stats"], [2, 6, 3, 0], "Rust records only the three admitted cancels")

    left, right = shared("owner", ("settledLifetime",))
    check(left["checks"], [["from-json", pending(b)], ["deleted", error(b, "error", "other")],
        ["other-instance", error(b, "error", "unknown")], ["original-instance", ready(b, "persisted")]],
        "serialized handle survives temporary deletion of the original instance")
    check(left["calls"], [b], "only original instance can run the original factory")
    check(left["stats"], [1, 2, 0, 0], "only original-instance fetches advance its counters")
    check(left["otherStats"], [0, 1, 0, 0], "matching public identity cannot recover a different instance's job")
    check(left["ownerLifetime"], [1, 1, 0], "pending factory released with last owner after route deletion")
    check(left["handleDataSurvives"], True, "serializable handle does not keep owner alive")
    check(left["settledLifetime"], 1, "Pi keeps settled factory data while owner is alive")
    check(right["settledLifetime"], 0, "Rust releases the settled factory input")

    left, right = shared("retainedFactory", ("afterRemote",))
    check(left["afterLocal"], 1, "a local abort leaves the blocked job resumable")
    check(left["afterRemote"], 1, "Pi cannot abort the non-cooperative Promise")
    check(right["afterRemote"], 0, "Rust drops the suspended factory on exact remote cancellation")
    check(left["afterCleanup"], 0, "cleanup releases both controlled factories")
    check(left["first"], error(b, "aborted", "other"), "local waiter abort is distinct from later remote cancel")
    check(left["afterCancel"], error(b, "error", "cancelled-job"), "subsequent fetch reports cancelled job")
    check(left["stats"], [1, 2, 1, 0], "one attempt at each public transition")

    dispatch, _ = shared("agentDispatch")
    check(dispatch["submissions"], [[["user", "input-" + model], history(model, "deferred")]
        for model in (a, b)], "both Agent selections share one provider and API")
    check(dispatch["handles"], [handles[a], handles[b]], "both Agent runs publish selected model identity")
    check(dispatch["distinct"], True, "Agent job identities never alias")
    check(dispatch["beforeFetch"], [[2, 0, 0, 0], 0], "Agent neither waits nor runs a factory on submission")
    check(dispatch["delivered"], [ready(model, "ready-" + model)[1] for model in (b, a)],
        "explicit fetch reverses both Agent submissions")
    check(dispatch["reads"], [[model, [["user", "input-" + model]], "same-provider-" + model]
        for model in (b, a)], "two Agent jobs retain independent selected model, session and prompt")
    check(dispatch["stats"], [2, 2, 0, 0], "Agent multi-model dispatch carries no ordinary call or retry")

    original = ["user", fixture["prompt"]]
    steer, follow = [["user", fixture[field]] for field in ("steering", "followUp")]
    empty = []

    def parked(model, prefix, stop="deferred"):
        return [*prefix, history(model, stop)]

    def terminal_signals(model, stop, history_row):
        return [["response", 200, 0, model], ["message_end", history_row],
            ["finish", stop, empty], ["turn_end", stop], ["agent_end"]]

    left, right = shared("agentNatural", ("submitted", "signals", "requests"))
    parked_a = parked(a, [original])
    next_a = [*parked_a, steer, history(a, "stop", "next"), follow]
    check(left["submitted"], [[*next_a, history(a, "stop", "last")], [3, 0, 0, 0]], "Pi naturally drains both queues")
    check(left["requests"], [["next", a, [*parked_a, steer]], ["last", a, next_a]], "Pi requests retain unresolved history")
    check(right["submitted"], [parked_a, [1, 0, 0, 2]], "Rust parks at pending result")
    check(right["requests"], [], "Rust automatic continuation issues no request with a pending placeholder")
    check(left["factories"], [], "no implicit fetch while handling queued input")
    first_signals = [["agent_start"], ["turn_start"], ["message_end", original]]
    parked_signals = [*first_signals, *terminal_signals(a, "deferred", parked_a[-1])]
    check(right["signals"], parked_signals, "Rust parked terminal lifecycle")
    check(left["signals"][:len(parked_signals) - 1], parked_signals[:-1], "Pi parked lifecycle through TurnEnd")
    check([row for row in left["signals"] if row[0] == "request"], [["request", "next"], ["request", "last"]], "Pi normal request order")
    check(left["signals"][-1], ["agent_end"], "Pi ends after the two requests")

    def paired_resume(name, prefix, is_tool):
        trace, _ = shared(name)
        pending_history = parked(b, prefix)
        steps = trace["signals"]
        check(trace["submitted"], [pending_history, [1, 0, 0, 2]], name + ": parked after submit")
        check(trace["polled"], pending(b), name + ": waits once")
        check(trace["fetched"], [pending_history, [1, 2, 0, 2]], name + ": fetch does not change Agent history")
        check(trace["factories"], [["ready", b, prefix, "agent-fixture"]], name + ": original submission history")
        before = [["agent_start"], ["turn_start"], ["message_end", original],
            *terminal_signals(b, "deferred", pending_history[-1])]
        check(steps[:len(before)], before, name + ": pending end precedes host resume")
        if is_tool:
            args = fixture["toolCall"]["arguments"]
            tool_id, tool = fixture["toolCall"]["id"], fixture["tool"]["name"]
            call = [[tool_id, tool, args]]
            tool_history = history(b, "toolUse", calls=call)
            confirmed = ["result", tool_id, tool, "recorded:7", False]
            replay = [*prefix, tool_history, confirmed]
            check(trace["tailRejected"], True, "loaded assistant tail is not an execution request")
            check(trace["ready"], [["start", "toolcall_start", "toolcall_delta", "toolcall_end", "done:toolUse"],
                result(b, "toolUse", calls=call)], "ready fetch carries original tool proposal")
            check(trace["installed"], [prefix, [1, 2, 0, 2]], "host selects explicit delivery once")
            check(trace["requests"], [["next", b, replay]], "next real request includes original proposal and tool result")
            check(trace["resumed"], [[*replay, history(b, "stop", "next")], [2, 3, 0, 1]], "one tool execution and one continuation")
            check(steps[len(before):], [["agent_start"], ["turn_start"], ["response", 200, 0, b],
                ["message_end", tool_history], ["tool_execution_start", tool_id], ["authorize", {"count": 7}],
                ["execute", tool_id, {"count": 7}], ["tool_execution_end", tool_id], ["message_end", confirmed],
                ["finish", "toolUse", [tool_id]], ["turn_end", "toolUse"], ["turn_start"], ["response", 200, 0, b],
                ["request", "next"], *terminal_signals(b, "stop", history(b, "stop", "next"))[1:]],
                "converted authorization/execution then history, TurnEnd and request")
        else:
            installed = [*prefix, history(b, "stop", "resolved text")]
            final = [*installed, steer, history(b, "stop", "next"), follow]
            check(trace["tailRejected"], None, "queued host input permits continuation")
            check(trace["ready"], ready(b, "resolved text"), "plain ready result")
            check(trace["installed"], [installed, [1, 2, 0, 2]], "host replaces pending with ready text")
            check(trace["requests"], [["next", b, [*installed, steer]], ["last", b, final]],
                "steering precedes follow-up using replaced history")
            check(trace["resumed"], [[*final, history(b, "stop", "last")], [3, 2, 0, 0]], "both queued inputs delivered once")

    paired_resume("agentText", [original], False)
    paired_resume("agentTool", [["system", [fixture["tool"]["name"]]], original], True)

    for side, trace in (("Pi", pi), ("Rust", rust)):
        cancellation = trace["agentCancellation"]
        check([row["mode"] for row in cancellation], ["response", "start"], side + ": two Agent cancellation phases")
        for trial in cancellation:
            committed = side == "Pi" or trial["mode"] == "start"
            stop_reason = "deferred" if side == "Pi" and trial["mode"] == "start" else "aborted"
            check(trial["signals"], [["response", 200, 0, b], ["assistant_start"],
                ["assistant_end", stop_reason, committed], ["finish", stop_reason, []],
                ["turn_end", stop_reason], ["agent_end"]], side + ": cancelled Agent event order")
            check(trial["handle"], handles[b] if committed else None, side + ": handle publication boundary")
            check(trial["state"], parked(b, [original], stop_reason) if side == "Pi" else [original],
                side + ": durable history after Agent cancellation")
            check(trial["ready"], ready(b, "after abort") if committed else None, side + ": explicit retrieval after Agent cancellation")
            check(trial["stats"], [1, int(committed), 0, 0], side + ": no implicit retry or fetch")
            check(trial["factories"], int(committed), side + ": no premature factory work")
            if side == "Rust":
                check(trial["error"], True, "Rust propagates explicit in-run abort")
    return check.count


def controls(pi, rust, fixture):
    def early_history(left, right):
        for trace in (left, right):
            trace["agentText"]["fetched"][0] = trace["agentText"]["installed"][0]

    def tool_result_late(_, right):
        steps = right["agentTool"]["signals"]
        end = next(i for i, row in enumerate(steps) if row[:1] == ["message_end"] and row[1][0] == "result")
        request = steps.index(["request", "next"])
        steps[end], steps[request] = steps[request], steps[end]

    mutations = {
        "wrong-sibling-route": lambda _, r: r["dispatch"]["submit"][1][1].__setitem__(1, fixture["models"][0]["id"]),
        "early-factory": lambda p, r: [s["dispatch"]["beforeFetch"].__setitem__(1, 1) for s in (p, r)],
        "forged-cancel-admitted": lambda _, r: r["cancellation"].__setitem__("rejected", False),
        "retained-owner-input": lambda _, r: r["owner"]["ownerLifetime"].__setitem__(2, 1),
        "early-history": early_history,
        "tool-result-after-request": tool_result_late,
        "lost-postcommit-handle": lambda _, r: r["agentCancellation"][1].__setitem__("handle", None),
    }
    for name, change in mutations.items():
        left, right = deepcopy(pi), deepcopy(rust)
        change(left, right)
        try:
            grade(left, right, fixture)
        except ValueError:
            continue
        raise ValueError("comparator accepted intentional mutation: " + name)
    return list(mutations)
