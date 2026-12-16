"""Grade native Bedrock body, retry episodes and terminal order."""
import argparse
from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path
from uuid import UUID
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash
from agent.replay_agent_strict_cleanup import write
from providers.replay_bedrock_native import fixture
from lifecycle.replay_telemetry import require


HTTP = {"ok": 200, "hold": 200, "strict": 400, "validation": 400, "throttle": 429, "transient": 503}
MODELED = {"validation": "ValidationException", "throttle": "ThrottlingException",
           "transient": "ServiceUnavailableException"}
RAW = ["messageStart", "contentBlockDelta", "contentBlockStop", "messageStop", "metadata"]
DISPLAY = ["start", "text_start", "text_delta", "text_end"]


def body(step, spec, rebuilt):
    value = {"inferenceConfig": {"maxTokens": spec["maxTokens"]},
             "messages": [{"role": "user", "content": [{"text": "fixture"}]}]}
    if "metadata" in step:
        value["requestMetadata"] = step["metadata"]
    guard = step.get("patch", {}).get("guardrailConfig")
    if guard is not None:
        value["guardrailConfig"] = {name: val for name, val in guard.items()
                                    if name != "ignored" and val is not None}
    if step.get("strict") or step.get("toolChoice"):
        schema = spec["schema"]
        tool = {"name": "lookup", "description": "lookup"}
        if step.get("strict") and not rebuilt:
            schema = {"type": "object", "required": ["query"], "additionalProperties": False,
                      "properties": {"query": {"anyOf": [{"type": "string"}, {"type": "null"}]}}}
            tool["strict"] = True
        tool["inputSchema"] = {"json": schema}
        value["toolConfig"] = {"tools": [{"toolSpec": tool}]}
    if step.get("toolChoice"):
        value["toolConfig"]["toolChoice"] = {"tool": {"name": "lookup"}}
        value["inferenceConfig"]["temperature"] = 0.25
    return value


def backoffs(step, draws):
    count = 0
    waits = []
    for index, reply in enumerate(step["replies"]):
        if reply == "strict":
            count = 0
            continue
        if reply in ("throttle", "transient") and (index + 1 < len(step["replies"]) or step.get("cancel")):
            base = 1000 if reply == "throttle" else 50
            delay = int(draws[len(waits)] * min(20_000, base * (2 ** count)))
            hint = step.get("hintMs", delay)
            waits.append(max(delay, min(hint, delay + 5_000)))
            count += 1
    return waits


def assess(trace, spec, header_differences=None):
    checked = 0
    post_total = 0

    def equal(actual, expected, label):
        nonlocal checked
        require(actual, expected, label)
        checked += 1

    equal(trace["openSockets"], 0, "peer connections settled")
    equal(sorted(trace["held"], key=lambda row: row["side"]),
          [{"id": "adaptive-rebuild-cancel-after", "side": side, "closed": True,
            "finished": False, "acknowledged": True}
           for side in ("pi", "rust")], "held connection closed without server EOF")
    ids = sorted(step["id"] for step in spec["cases"])
    for side in ("pi", "rust"):
        equal(sorted(trace[side]), ids, side + " cases")
        equal(sorted(trace["wire"][side]), ids, side + " POST inventory")
        invocations = set()
        for step in spec["cases"]:
            name = step["id"]
            label = side + "/" + name
            row = trace[side][name]
            posts = trace["wire"][side][name]
            replies = step["replies"]
            cancel = step.get("cancel")
            rebuilt = False
            order = ["cleanup", "payload"] if step.get("cleanup") else ["payload"]
            episode = None
            attempt = 0
            equal([p["reply"] for p in posts], replies, label + " admitted sends")
            post_total += len(posts)
            for post, reply in zip(posts, replies, strict=True):
                attempt += 1
                tag = f"{label}/send-{attempt}"
                equal(post["status"], HTTP[reply], tag + " status")
                equal(post["path"], f"/model/{step['model']}/converse-stream", tag + " route")
                equal(post["body"], body(step, spec, rebuilt), tag + " Converse document")
                if "httpVersion" in post or "http2" in step:
                    equal(post.get("httpVersion"), "2.0" if step.get("http2") else "1.1",
                          tag + " HTTP version")
                equal(post.get("retryHeaders"), step.get("retryHeaders") if HTTP[reply] != 200 else None,
                      tag + " response header order")
                equal(post["attempt"], f"attempt={attempt}; max={step['maxAttempts']}", tag + " Smithy counter")
                invocation = UUID(post["invocation"])
                if attempt == 1:
                    equal(invocation not in invocations, True, tag + " fresh invocation")
                    invocations.add(invocation)
                    episode = invocation
                equal(invocation, episode, tag + " stable invocation")
                order.append(f"http:{post['status']}")
                if reply == "strict":
                    order.append("payload")
                    rebuilt, attempt = True, 0
            if cancel in ("before", "retry", "recheck"):
                order.append("gate")
            if cancel:
                order.append("cancel")
            equal(row["order"], order, label + " payload/HTTP/permission order")
            equal(row["metadata"], [step.get("metadata")] * order.count("payload"), label + " hook metadata")
            expected_backoffs = backoffs(step, spec["draws"]) if step.get("controlled") or (
                cancel == "backoff" and side == "pi") else []
            if header_differences is not None and side == "rust" and step.get("retryHeaders") \
                    and row["backoffs"] != expected_backoffs:
                header_differences.append({"case": name, "expectedMs": expected_backoffs,
                                           "actualMs": row["backoffs"]})
            else:
                equal(row["backoffs"], expected_backoffs, label + " exact jittered backoff")
            if side == "pi":
                equal(row["gates"], {"before": 1, "retry": 1, "recheck": 2}.get(cancel, 0),
                      label + " adaptive wait count")
            else:
                clocks = ([5 + 4 * index for index in range(len(expected_backoffs))] if step.get("adaptive")
                          else [5 if cancel and cancel != "backoff" else 2] * len(expected_backoffs))
                equal(row["readsAtAdmission"], clocks,
                      label + " no limiter reservation during backoff admission")
            check_terminal(equal, row, step, spec, side, label)
    return {"callsPerSide": len(spec["cases"]), "postsAcrossSides": post_total, "assertions": checked,
            "closedHeldPerSide": 1}


def check_terminal(equal, row, step, spec, side, label):
    reply = step["replies"][-1]
    remote_stop = step.get("reason", "end_turn") if reply == "ok" else None
    streaming = reply in ("ok", "hold")
    failure = not streaming or step.get("reason") is not None
    stop = "aborted" if step.get("cancel") else "error" if failure else "stop"
    equal(row["raw"], RAW if reply == "ok" else RAW[:2] if reply == "hold" else [],
          label + " raw order")
    equal(row.get("tail"), spec["tail"] if reply == "ok" else None, label + " raw trace and metrics")
    expected_events = DISPLAY if reply == "ok" else DISPLAY[:3] if reply == "hold" else []
    equal(row["stream"], expected_events + ["done" if stop == "stop" else "error"], label + " public stream")
    terminal = row["terminal"]
    equal(terminal["stop"], stop, label + " stop reason")
    equal(terminal["rawStop"], remote_stop, label + " raw stop reason")
    equal(terminal["text"], "sample" if streaming else "", label + " partial text")
    equal(terminal["usage"], [21, 5] if reply == "ok" and not step.get("failTail") else [0, 0], label + " usage")
    if stop == "stop":
        equal(terminal["error"], None, label + " success text")
    elif side == "rust":
        cause = terminal["cause"]
        expected = "Cancelled" if stop == "aborted" else "CallbackPhase" if step.get("failTail") else (
            "StreamError" if streaming else "ServiceFault")
        equal(cause["name"], expected, label + " typed cause")
        if expected == "ServiceFault":
            equal(cause["http_status"], HTTP[reply], label + " final HTTP status")
            equal(cause["error_name"], MODELED[reply], label + " final fault model")
            equal("fixture " not in terminal["error"], True, label + " safe error")
    elif not step.get("cancel"):
        marker = "fixture tail observer" if step.get("failTail") else (
            remote_stop if streaming else "fixture ")
        equal(marker in terminal["error"], True, label + " published reason")


def negative_controls(trace, spec):
    def no_metadata(value):
        value["wire"]["rust"]["metadata-empty"][0]["body"].pop("requestMetadata")

    def lose_tail(value):
        value["rust"]["guardrail-filtered"]["raw"].pop()

    def add_retry(value):
        posts = value["wire"]["rust"]["adaptive-quota-mixed"]
        posts.append(posts[-1])

    def same_invocation(value):
        posts = value["wire"]["rust"]["quota-strict-shared"]
        posts[-1]["invocation"] = posts[-2]["invocation"]

    def use_speculative_delay(value):
        value["rust"]["adaptive-retry-cancel"]["readsAtAdmission"] = [6]

    def skip_refill_check(value):
        value["pi"]["adaptive-refill-recheck"]["gates"] = 1

    def late_cancel(value):
        value["rust"]["adaptive-rebuild-cancel-before"]["order"].remove("gate")

    def server_finished(value):
        value["held"][0]["finished"] = True

    def reorder_retry_hints(value):
        value["wire"]["rust"]["retry-aws-first"][0]["retryHeaders"].reverse()

    def ignore_priority(value):
        value["rust"]["retry-aws-first"]["backoffs"] = [1200]

    mutations = [no_metadata, lose_tail, add_retry, same_invocation, use_speculative_delay,
                 skip_refill_check, late_cancel, server_finished]
    if "retry-aws-first" in trace["rust"]:
        mutations += [reorder_retry_hints, ignore_priority]
    if "retry-h2-aws-repeat" in trace["rust"]:
        def drop_repeat(value):
            value["wire"]["rust"]["retry-h2-aws-repeat"][0]["retryHeaders"].pop()

        def skip_h2(value):
            value["wire"]["pi"]["retry-h2-aws-first"][0]["httpVersion"] = "1.1"

        mutations += [drop_repeat, skip_h2]
    if "retry-h2-standard-repeat-first" in trace["rust"]:
        def drop_standard_repeat(value):
            value["wire"]["pi"]["retry-h2-standard-repeat-first"][0]["retryHeaders"].pop(1)

        def use_later_standard_value(value):
            value["rust"]["retry-h2-standard-repeat-first"]["backoffs"] = [2400]

        mutations += [drop_standard_repeat, use_later_standard_value]
    verdict = {}
    for mutate in mutations:
        damaged = deepcopy(trace)
        mutate(damaged)
        try:
            assess(damaged, spec)
        except ValueError as error:
            verdict[mutate.__name__] = str(error)
        else:
            raise ValueError(f"comparator accepted {mutate.__name__}")
    return verdict


def grade(output, *, expect_header_differences=False):
    path = Path(output)
    provenance = json.loads((path / "report.json").read_bytes())
    spec = json.loads((path / "cases.json").read_bytes())
    require(spec, fixture(include_retry_headers=any("retryHeaders" in step for step in spec["cases"]),
                          include_retry_transports=any(step.get("http2") for step in spec["cases"]),
                          include_h2_standard_repeat=any(step.get("repeatedStandard") for step in spec["cases"])),
            "fixture identity")
    require(len(provenance["rounds"]) >= 3, True, "paired rounds")
    rounds = []
    differences = [] if expect_header_differences else None
    for record in provenance["rounds"]:
        raw = path / record["trace"]
        require(file_hash(raw), record["sha256"], "raw trace identity")
        trace = json.loads(raw.read_bytes())
        rounds.append(assess(trace, spec, differences))
    require(all(row == rounds[0] for row in rounds), True, "round observations match")
    if expect_header_differences and not differences:
        raise ValueError("expected retry header differences")
    summary = {"perRound": rounds[0], "rounds": len(rounds),
               "controls": {} if differences else negative_controls(trace, spec)}
    if differences:
        summary["headerDifferences"] = differences
    summary["verdictSha256"] = sha256(json.dumps(summary, sort_keys=True).encode()).hexdigest()
    write(path / "comparison.json", summary)
    print(json.dumps(summary, ensure_ascii=False))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--expect-header-differences", action="store_true")
    args = parser.parse_args()
    grade(args.output, expect_header_differences=args.expect_header_differences)
