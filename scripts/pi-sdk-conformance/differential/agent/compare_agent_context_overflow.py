"""Assert caller-visible recovery, history, and request ordering on each host."""

from collections import defaultdict
from copy import deepcopy
from hashlib import sha256
import json
import re

from streaming import replay_context_estimate as context
from streaming import replay_overflow as overflow
from providers.replay_builtin_routes import ANSWER


DISPLAY = ["update:text_start", "update:text_delta", "update:text_end"]


def turn(case, runtime, reply=None):
    route = case["route"]
    cancel = case.get("cancel") if reply is None else None
    if reply or "wire" not in case:
        stop, usage, text = "stop", [500, 20, 100, 50] if reply == "cache" else [12, 3, 0, 0], ANSWER
        statuses = [] if route == "google" else [200]
        display, known, over, recover = DISPLAY, True, False, False
    else:
        stop, events, posts, _, _, _ = overflow.exchange(case)
        statuses = [case.get("status", 200)] * posts
        display = ["update:" + event for event in events if event.startswith("text_")]
        usage, text = case.get("usage", [0, 0, 0, 0]), "frag" if case.get("text") else ""
        if cancel == "headers":
            statuses, display, usage, text = [], [], [0, 0, 0, 0], ""
        known = "usage" in case and cancel != "headers"
        over = case.get("overflow", False)
        recover = case.get("recoverable", False)
        if runtime == "rust":
            recover = case.get("rustRecoverable", recover)

    timeline = ["turn_start", "estimate", "payload"]
    if runtime == "rust" and len(statuses) == 2:
        timeline += ["response:429", "auto_retry_start", "response:429", "auto_retry_end"]
    else:
        timeline += [f"response:{status}" for status in statuses]
    if cancel in {"headers", "response"}:
        timeline.append("cancel:" + cancel)
    timeline += ["message_start", *display]
    if cancel in {"delta", "trailer"}:
        timeline.insert(timeline.index("update:text_delta") + 1, "cancel:" + cancel)
    timeline += ["message_end", "finish:" + stop, "turn_end"]
    verdict = {"stop": stop, "text": text, "usage": usage, "total": sum(usage), "overflow": over,
               "withoutWindow": over and stop == "error", "recoverable": recover}
    if runtime == "rust":
        verdict["reported"] = known
    return verdict, timeline, max(1, len(statuses))


def request_body(check, post, name, runtime, case):
    body = deepcopy(post["body"])
    route = case["route"]
    if route == "responses":
        for item in body["input"]:
            if item.get("role") == "user" and isinstance(item["content"], str):
                item["content"] = [{"type": "input_text", "text": item["content"]}]
            if item.get("role") == "assistant" and item.get("type") == "message":
                identifier = item.pop("id", None)
                expected = runtime == "pi"
                check(bool(re.fullmatch(r"msg_pi_\d+", identifier or "")), expected,
                      f"{runtime} {name} Responses text item ID")
                if not expected:
                    check(identifier, None, f"{runtime} {name} omitted Responses text item ID")
    if route == "anthropic":
        for item in body["messages"]:
            if isinstance(item["content"], str):
                item["content"] = [{"type": "text", "text": item["content"]}]
    return body


def transcript_text(body, route):
    if route == "google":
        entries, blocks = body["contents"], "parts"
    elif route == "responses":
        entries, blocks = body["input"], "content"
    else:
        entries, blocks = body["messages"], "content"
    values = []
    for item in entries:
        if item.get("role") not in {"assistant", "user", "model"}:
            continue
        content = item[blocks]
        values.append(content if isinstance(content, str) else
                      "".join(block["text"] for block in content if "text" in block))
    return values


def callback_body(check, payload, case, route, label):
    """Check native SDK options before projecting them to the wire form."""
    payload = deepcopy(payload)
    if case["route"] == "google":
        check(payload.pop("model", None), route["model"], label + " Gemini callback model")
        config = payload.pop("config", {})
        check(config.pop("automaticContinuation", None), False, label + " Gemini callback continuation switch")
        check(config.pop("abortSignal", None), {}, label + " Gemini callback abort signal")
        instruction = config.pop("systemInstruction", None)
        payload["generationConfig"] = config
        if instruction is not None:
            payload["systemInstruction"] = {"parts": [{"text": instruction}], "role": "user"}
    elif case["route"] == "mistral":
        payload["max_tokens"] = payload.pop("maxTokens", None)
    elif case["route"] == "bedrock":
        check(payload.pop("modelId", None), route["model"], label + " Bedrock callback model")
    return payload


def request_batches(check, case, runtime, route, row, posts, estimates, attempts, task, kinds):
    name = f"{runtime} {case['id']}"
    check(len(posts), sum(attempts), name + " POST count")
    check(len(row["payloads"]), len(estimates), name + " payload callback count")
    seen = []
    offset = 0
    for index, (estimate, count, kind) in enumerate(zip(estimates, attempts, kinds, strict=True)):
        batch = posts[offset:offset + count]
        offset += count
        for post in batch:
            label = f"{name} POST {index + 1}"
            check(post["method"], "POST", label + " method")
            check(post["path"], "/" + case["id"] + route["path"], label + " endpoint")
            auth = overflow.TOKEN if route["auth"] != "authorization" else "Bearer " + overflow.TOKEN
            check(post["headers"].get(route["auth"]), [auth], label + " auth")
            if case["route"] not in {"google", "bedrock"}:
                check(post["body"].get("model"), route["model"], label + " requested model")
                check(post["body"].get("stream"), True, label + " streaming")
            limit = post["body"]
            for key in route["limit"].split("."):
                limit = limit.get(key, {}) if isinstance(limit, dict) else None
            cap = context.expected_cap(case, estimate["tokens"])
            check(limit, max(16, cap) if case["route"] == "responses" else cap, label + " actual output ceiling")
            payload = row["payloads"][index] if index < len(row["payloads"]) else None
            if payload is not None and runtime == "pi":
                payload = callback_body(check, payload, case, route, label)
            check(post["body"], payload, label + " actual body vs frozen payload callback")
            if kind != "initial":
                expected_text = ["summary", "kept", task]
                if kind == "fresh":
                    expected_text += [ANSWER, "tail"]
                check(transcript_text(post["body"], case["route"]), expected_text,
                      label + " compacted history retains the original task")
            seen.append(request_body(check, post, label, runtime, case))
    return seen


def check_side(check, case, route, runtime, row, posts, compacted, before_estimate):
    name = f"{runtime} {case['id']}"
    is_rust = runtime == "rust"
    mode = case["mode"]
    initial = row["initial"]
    compacted = [*compacted, initial[-1]]
    tail_tokens = (len(initial[-1][1].encode("utf-16-le")) + 6) // 7
    compacted_estimate = context.estimate_fields((6 + tail_tokens, 0, 6 + tail_tokens, None))
    first = turn(case, runtime)
    restart = mode == "restart" and first[0]["withoutWindow"]
    more = mode == "turn" and first[0]["recoverable"] and not case.get("cancelPrepare")
    cancel_prepare = case.get("cancelPrepare", False)
    cached_third = mode == "refresh"
    planned = [("initial", first, before_estimate)]
    if restart or more or cached_third:
        reply = None if case.get("second") == "repeat" else ("cache" if cached_third else "ok")
        planned.append(("compacted", turn(case, runtime, reply), compacted_estimate))
    if cached_third:
        planned.append(("fresh", turn(case, runtime, "ok"), context.estimate_fields((672, 670, 2, 4))))

    steps, estimates, terminals, attempts, finished = ["agent_start"], [], [], [], []
    pi_durable = list(initial)
    result_contexts, durable, outcomes = [], [], []
    for index, (kind, (verdict, sequence, count), estimate) in enumerate(planned):
        if index:
            if restart:
                steps += ["agent_end", "settled", "replace", "agent_start"]
                pi_durable = list(compacted)
            else:
                steps.append("prepare")
        steps += sequence
        estimates.append(estimate)
        attempts.append(count)
        verdict = verdict | {"provider": case["provider"], "model": route["model"], "api": route["api"]}
        terminals.append(verdict)
        base = list(initial if kind == "initial" else compacted)
        if kind == "fresh":
            base += [["assistant", ANSWER, "stop", 670], ["user", "tail"]]
        message = ["assistant", verdict["text"], verdict["stop"], verdict["total"]]
        completed = base + [message]
        finished.append({"verdict": verdict, "history": completed})
        pi_durable.append(message)

        boundary = index == len(planned) - 1 or restart
        if boundary:
            stop = verdict["stop"]
            outcome = stop if stop in {"error", "aborted"} else "ok"
            durable.append((base if outcome != "ok" else completed) if is_rust else list(pi_durable))
            result_contexts.append(base if stop == "aborted" else completed)
            outcomes.append(outcome)
    active_estimates = estimates[:]
    if cancel_prepare:
        steps.append("prepare")
        if is_rust:
            outcomes[-1] = "aborted"
            durable[-1] = initial
        else:
            started = ["turn_start", "estimate", "message_start", "message_end", "finish:aborted", "turn_end"]
            steps += started
            estimates.append(compacted_estimate)
            verdict = terminals[0] | {"stop": "aborted", "text": "", "usage": [0, 0, 0, 0], "total": 0,
                                      "overflow": False, "withoutWindow": False, "recoverable": False}
            terminal = ["assistant", "", "aborted", 0]
            finished.append({"verdict": verdict, "history": compacted + [terminal]})
            terminals.append(verdict)
            durable[-1].append(terminal)
    steps += ["agent_end", "settled"]
    check(row["steps"], steps, name + " ordered events and callbacks")
    check(row["estimates"], estimates, name + " estimate anchors")
    check(row["finishes"], finished, name + " finish hook history and verdict")
    check(row["terminals"], terminals, name + " terminal assistant events")
    check(row["runs"], durable, name + " settled durable histories")
    if is_rust:
        check(row["outcomes"], outcomes, name + " typed run outcome")
        check(row["resultContexts"], result_contexts, name + " returned in-run context")
    bodies = request_batches(check, case, runtime, route, row, posts, active_estimates, attempts, initial[-1][1],
                             [kind for kind, _, _ in planned])
    return bodies


def replay_agent(cases, round_, direct):
    checks = overflow.Checks()
    ids = [case["id"] for case in cases["cases"]]
    by_runtime = {side: {row["id"]: row for row in raw["observed"]["rows"]} for side, raw in round_.items()}
    posts = {}
    expected_closed = {case["id"]: True for case in cases["cases"]
                       if case.get("cancel") in {"delta", "trailer", "headers"}}
    for side, raw in round_.items():
        checks([row["id"] for row in raw["observed"]["rows"]], ids, side + " Agent cases")
        checks(raw["closed"], expected_closed, side + " held cancellation connections closed")
        grouped = defaultdict(list)
        for post in raw["posts"]:
            grouped[post["id"]].append(post)
        checks(list(grouped), ids, side + " case order on the wire")
        posts[side] = grouped
    if checks.differences:
        return checks

    # The fixture replaces the final message with the original task. Check the
    # retained prefix independently, even when no Responses case was requested.
    preserved = [["system", "system"], ["user", "summary"], ["assistant", "kept", "stop", 9500]]
    for case in cases["cases"]:
        name = case["id"]
        route = cases["routes"][case["route"]]
        ref, curr = (by_runtime[side][name] for side in ("pi", "rust"))
        checks(curr["initial"], ref["initial"], name + " same starting history")
        if not curr["initial"] or not ref["initial"]:
            checks(False, True, name + " non-empty starting history")
            continue
        bodies = {
            side: check_side(checks, case, route, side, row, posts[side][name], preserved,
                             direct["pi"]["observed"]["utility"]["history"][case["history"]])
            for side, row in (("pi", ref), ("rust", curr))
        }
        wanted = bodies["pi"][:1] if case.get("rustRecoverable") is False else bodies["pi"]
        checks(bodies["rust"], wanted, name + " complete normalized wire requests")
        if case["mode"] == "observe" and case.get("direct", True):
            for side in ("pi", "rust"):
                previous = [post for post in direct[side]["posts"] if post["id"] == name]
                if len(previous) != 1:
                    checks(len(previous), 1, f"{side} {name} direct SDK request count")
                    continue
                body = request_body(checks, previous[0], name + " direct", side, case)
                checks(bodies[side], [body], f"{side} {name} Agent vs direct SDK wire")
    return checks


def probe_mutations(cases, agent, direct):
    def request(trace):
        row = next(post for post in trace["rust"]["posts"] if post["id"] == "chat-length-at-clamp")
        row["body"]["max_tokens"] = 64

    def truncated_output(trace):
        rows = trace["rust"]["observed"]["rows"]
        row = next(row for row in rows if row["id"] == "chat-length-at-clamp")
        row["terminals"][0]["recoverable"] = False

    def wrong_history(trace):
        posts = [post for post in trace["rust"]["posts"] if post["id"] == "chat-explicit-restart"]
        posts[1]["body"]["messages"].reverse()

    def extra_post(trace):
        posts = trace["rust"]["posts"]
        offset = next(i for i, post in enumerate(posts) if post["id"] == "chat-explicit-repeated")
        posts.insert(offset, deepcopy(posts[offset]))

    def cancelled_usage(trace):
        row = next(row for row in trace["rust"]["observed"]["rows"] if row["id"] == "chat-trailer-cancel")
        row["terminals"][0]["total"] = 0

    def dropped_close(trace):
        row = next(row for row in trace["rust"]["observed"]["rows"] if row["id"] == "chat-delta-cancel")
        row["steps"].remove("update:text_end")

    checks = {}
    selected = {case["id"] for case in cases["cases"]}
    for name, mutate in (
        ("chat-length-at-clamp", request), ("chat-length-at-clamp", truncated_output),
        ("chat-explicit-restart", wrong_history), ("chat-explicit-repeated", extra_post),
        ("chat-trailer-cancel", cancelled_usage), ("chat-delta-cancel", dropped_close),
    ):
        if name not in selected:
            continue
        changed = deepcopy(agent)
        mutate(changed)
        checks[mutate.__name__] = bool(replay_agent(cases, changed, direct).differences)
    return checks


def verify(cases, estimates, diagnosis, rounds, *, selected=False, published=True):
    differences, totals, trace_digests = [], defaultdict(int), []
    if not rounds or not cases["cases"]:
        raise ValueError("expected paired rounds and Agent cases")
    direct = {"context": (context, estimates)}
    if diagnosis["wire"]:
        direct["overflow"] = (overflow, diagnosis)
    posts = {name: defaultdict(int) for name in (*direct, "agent")}
    for index, round_ in enumerate(rounds, 1):
        if set(round_) != set(posts) or any(set(pair) != {"pi", "rust"} for pair in round_.values()):
            raise ValueError(f"incomplete or unexpected observations in round {index}")
        for name, (module, fixture) in direct.items():
            p, r = round_[name]["pi"], round_[name]["rust"]
            options = {"wire_only": selected} if name == "overflow" else {}
            result = module.compare(fixture, p["observed"], r["observed"], p["posts"], r["posts"],
                                    p["closed"], r["closed"], published=published, **options)
            totals[name] += result["checks"]
            differences.extend({"round": index, "suite": name, **diff} for diff in result["differences"])
        replay = replay_agent(cases, round_["agent"], round_["context"])
        totals["agent"] += replay.count
        differences.extend({"round": index, "suite": "agent", **diff} for diff in replay.differences)
        normalized = {}
        for suite, lanes in round_.items():
            normalized[suite] = {}
            for side, raw in lanes.items():
                posts[suite][side] += len(raw["posts"])
                # Drop machine/framework-injected headers and random IDs. All
                # full request headers remain available in the raw receipt.
                normalized[suite][side] = {
                    "posts": [{key: post[key] for key in ("id", "method", "path", "body")} for post in raw["posts"]],
                    "closed": raw["closed"],
                    "events": [row.get("events", row.get("steps")) for row in raw["observed"]["rows"]],
                }
        raw = json.dumps(normalized, sort_keys=True, separators=(",", ":")).encode()
        trace_digests.append(sha256(raw).hexdigest())
    if len(set(trace_digests)) != 1:
        differences.append({"suite": "repeatability", "check": "normalized observations changed"})
    mutations = {}
    if not any(diff["suite"] == "agent" for diff in differences):
        mutations = probe_mutations(cases, rounds[0]["agent"], rounds[0]["context"])
        if not selected and len(mutations) != 6:
            differences.append({"suite": "agent-mutation", "check": "expected all six controls"})
    differences.extend({"suite": "agent-mutation", "check": key} for key, caught in mutations.items() if not caught)
    return {"rounds": len(rounds), "checks": dict(totals), "posts": posts, "traceSha256": trace_digests,
            "differences": differences, "mutations": mutations}
