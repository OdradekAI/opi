"""Replay Codex WebSocket and SSE over one loopback peer with Pi 1.6.1 and Rust."""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import platform
import re
import subprocess
import tarfile
from collections import Counter
from dataclasses import dataclass
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, REPO_ROOT, file_hash, run_json
from auth.replay_radius_profile import verify_product
from lifecycle.replay_telemetry import require, verify_baseline

OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/codex/observe_codex_transport.mjs"
SOURCES = (
    "api/openai-codex-responses", "api/openai-codex-responses.lazy",
    "api/openai-responses-shared", "providers/openai-codex", "models", "session-resources",
)
AI_ARCHIVE = "192c407bd69c06358c68519aa6290adc8362b132bee9117480c7604456d5073b"
PRODUCT_DISPATCHER = "dist/core/http-dispatcher.js"
CLAIMS = {"https://api.openai.com/auth": {"chatgpt_account_id": "acct-1"}}
BEARER = "Bearer fixture." + base64.urlsafe_b64encode(
    json.dumps(CLAIMS, separators=(",", ":")).encode(),
).decode().rstrip("=") + ".fixture"
PARTIAL_RAW = ["response.created", "response.output_item.added", "response.content_part.added",
               "response.output_text.delta"]
SUCCESS_RAW = PARTIAL_RAW[1:] + ["response.output_item.done", "response.completed"]
SEED = ("one",)
FOLLOW = ("one", "two")


def upgrade(connection, status=101):
    return ("upgrade", connection, status)


def create(connection, previous=None):
    return ("create", connection, previous)


POST = ("post", None, None)
FIRST_WS = (upgrade(1), create(1))
NEXT_WS = (upgrade(2), create(2))


@dataclass(frozen=True)
class Call:
    input: tuple[str, ...]
    requests: tuple
    outcome: str = "done"
    session: str = "target"
    raw_prefix: tuple[str, ...] = ()


def cases(side):
    warm = Call(SEED, FIRST_WS, "seed")
    sse_follow = Call(FOLLOW, (POST,))
    partial = Call(SEED, FIRST_WS, "partial")
    return {
        "reuse-auto": {"warm": warm, "follow": Call(FOLLOW, (create(1, "resp_warm"),))},
        "reuse-websocket-cached": {"warm": warm, "follow": Call(FOLLOW, (create(1, "resp_warm"),))},
        "reuse-websocket": {"warm": warm, "follow": Call(FOLLOW, (create(1),))},
        "idle-reconnect": {"warm": warm, "disconnect": None, "follow": Call(FOLLOW, NEXT_WS)},
        "missing-context": {"warm": warm, "retry": Call(FOLLOW, (create(1, "resp_warm"), *NEXT_WS),
                                                        raw_prefix=("response.in_progress", "error"))},
        "repeated-limit": {"warm": warm, "retry": Call(FOLLOW, (create(1, "resp_warm"), *NEXT_WS, POST),
                                                       raw_prefix=("error", "error")),
                           "sticky": Call((*FOLLOW, "three"), (POST,))},
        "upgrade-status": {"fallback": Call(SEED, (upgrade(1, 503), POST)), "follow": sse_follow},
        "pre-progress-eof": {"fallback": Call(SEED, (*FIRST_WS, POST)), "follow": sse_follow},
        "post-progress-close": {"partial": partial, "follow": sse_follow},
        "post-progress-eof": {"partial": partial, "follow": sse_follow},
        "cancel-websocket": {"warm": Call(SEED, FIRST_WS, "seed", "control"),
                             "target-warm": Call(SEED, NEXT_WS, "seed"),
                             "cancel": Call(FOLLOW, (create(2, "resp_target-warm"),), "cancel"),
                             "cleanup": None,
                             "control-after": Call(FOLLOW, (create(1, "resp_warm"),), session="control"),
                             "target-after": Call(FOLLOW, (upgrade(3), create(3)))},
        "cancel-fallback": {"cancel": Call(SEED, (*FIRST_WS, POST), "cancel"), "cleanup": None,
                            "follow": sse_follow if side == "pi" else Call(FOLLOW, NEXT_WS)},
        "sse-only": {"sse": Call(SEED, (POST,))},
    }


def body(session, user_input, previous=None):
    items = [{"role": "developer", "content": "system prompt"}] if previous is None else []
    items.extend({"role": "user", "content": [{"type": "input_text", "text": text}]}
                 for text in (user_input if previous is None else user_input[-1:]))
    return {
        "model": "gpt-5.4", "store": False, "stream": True, "input": items,
        "prompt_cache_key": session, "max_output_tokens": 128000, "temperature": 0.2,
        "tools": [{"type": "function", "name": "read", "description": "Read a file",
                   "parameters": {"type": "object"}, "strict": None}],
        "include": ["reasoning.encrypted_content"], "text": {"verbosity": "low"},
        "reasoning": {"effort": "high", "summary": "auto"}, "tool_choice": "auto", "parallel_tool_calls": True,
        **({"previous_response_id": previous} if previous else {}),
    }


def check_call(check, name, step, row, spec, side):
    session = f"{name}-{spec.session}"
    received = row["requests"]
    check([request["kind"] for request in received], [kind for kind, *_ in spec.requests], "route order")
    for request, (kind, connection, detail) in zip(received, spec.requests):
        if request["kind"] != kind:
            continue
        check(request["step"], step, f"{kind} stage")
        if kind != "post":
            check(request["connection"], connection, f"{kind} connection")
        if kind == "create":
            check(request["body"], {"type": "response.create", **body(session, spec.input, detail)}, "WS body")
            continue
        headers = request["headers"]
        check(request["path"], "/fixture/codex/responses", f"{kind} path")
        for key, value in {"authorization": BEARER, "chatgpt-account-id": "acct-1", "originator": "opi" if side == "rust" else "pi",
                           "session-id": session, "x-client-request-id": session}.items():
            check(headers.get(key), value, f"{kind} {key}")
        if kind == "upgrade":
            check(request["method"], "GET", "Upgrade method")
            check(request["status"], detail, "Upgrade status")
            check(headers.get("upgrade"), "websocket", "Upgrade header")
            check(headers.get("openai-beta"), "responses_websockets=2026-02-06", "Upgrade beta")
        else:
            check(request["method"], "POST", "SSE method")
            check(headers.get("accept"), "text/event-stream", "SSE Accept")
            check(headers.get("openai-beta"), "responses=experimental", "SSE beta")
            check(headers.get("content-encoding"), "zstd" if side == "pi" else None, "SSE encoding")
            check(request["body"], body(session, spec.input), "SSE body")

    result = row["result"]
    failed = spec.outcome in ("partial", "cancel")
    cancelled = spec.outcome == "cancel"
    check(result["payloads"], [body(session, spec.input)], "single full payload callback")
    events = ["start"]
    if spec.outcome != "seed":
        events.extend(["text_start", "text_delta"])
        if not failed:
            events.append("text_end")
    events.append("error" if failed else "done")
    check(result["events"], events, "public event order")
    callbacks = ["payload", *(f"raw:{event}" for event in spec.raw_prefix)]
    if POST in spec.requests:
        callbacks.append("response:200")
    raw = ["response.done"] if spec.outcome == "seed" else PARTIAL_RAW if failed else SUCCESS_RAW
    check(result["callbacks"], callbacks + [f"raw:{event}" for event in raw], "callback order")
    stop = "aborted" if cancelled else "error" if failed else "stop"
    check(result["stop"], stop, "stop reason")
    check(result["cancelled"], cancelled, "caller cancellation")
    check(result["responseId"], f"resp_{step}", "response ID")
    check(result["usage"], [0, 0, 0, 0 if side == "pi" else None] if failed else [5, 3, 0, 8], "usage")
    check(result["text"], "partial answer" if failed else "" if spec.outcome == "seed" else "Hello from SSE", "text")
    check(bool(result["error"]), failed, "terminal error")


def compare(trace):
    issues = []

    def check_at(where):
        def check(actual, expected, label):
            if type(actual) is not type(expected) or actual != expected:
                issues.append(f"{where} {label}: expected {expected!r}, got {actual!r}")
        return check

    check_at("manifest")(list(trace), list(cases("pi")), "scenarios")
    for side in ("pi", "rust"):
        for name, steps in cases(side).items():
            result = trace[name][side]
            check = check_at(f"{side}/{name}")
            check(list(result["calls"]), list(steps), "steps")
            check(result["allSocketsReleased"], True, "peer confirms final release")
            check(result["cleanupRequests"], [], "cleanup sends no model requests")
            closes = {connection: (1000, "debug_close" if side == "pi" else "")
                      for spec in steps.values() if spec for kind, connection, status in spec.requests
                      if kind == "upgrade" and status == 101}
            retired = {
                "idle-reconnect": {1: (1001, "")}, "missing-context": {1: (1000, "done")},
                "repeated-limit": {1: (1000, "done"), 2: (1000, "done")}, "pre-progress-eof": {1: (1006, "")},
                "post-progress-close": {1: (1012, "")}, "post-progress-eof": {1: (1006, "")},
                "cancel-websocket": {2: (1000, "done")}, "cancel-fallback": {1: (1006, "")},
            }.get(name, {})
            closes.update(retired)
            check(sorted((item["connection"], item["code"], item["reason"]) for item in result["closes"]),
                  sorted((connection, code, reason) for connection, (code, reason) in closes.items()), "peer closes")
            final_clears = int(name in ("repeated-limit", "upgrade-status", "pre-progress-eof",
                                        "post-progress-close", "post-progress-eof"))
            check(result["finalCleanup"], None if side == "pi" else {
                "closed": len(closes) - len(retired), "cleared": final_clears, "cancelled": 0,
            }, "public final cleanup")
            for step, spec in steps.items():
                row = result["calls"][step]
                at_step = check_at(f"{side}/{name}/{step}")
                if spec is not None:
                    check_call(at_step, name, step, row, spec, side)
                else:
                    at_step(row["requests"], [], "control sends no model requests")
                    if step == "disconnect":
                        # Pi observes the idle close immediately. Rust services it on acquire.
                        at_step(row["result"], {"connection": 1, "code": 1001, "reason": ""}
                                if side == "pi" else None, "idle close timing")
                    else:
                        at_step(row["result"], None if side == "pi" else {
                            "closed": 0, "cleared": int(name == "cancel-fallback"), "cancelled": 0,
                        }, "public targeted cleanup")
                released = {("post-progress-close", "partial"): {"connection": 1, "code": 1012, "reason": ""},
                            ("post-progress-eof", "partial"): {"connection": 1, "code": 1006, "reason": ""},
                            ("cancel-websocket", "cancel"): {"connection": 2, "code": 1000, "reason": "done"},
                            ("cancel-fallback", "cancel"): {"early": True}}.get((name, step))
                at_step(row["released"], released, "peer release at phase boundary")
    return issues


def counts(trace, side):
    rows = [row for pair in trace.values() for row in pair[side]["calls"].values()]
    kind = Counter(request["kind"] for row in rows for request in row["requests"])
    return {"calls": sum("events" in (row["result"] or {}) for row in rows),
            "events": sum(len((row["result"] or {}).get("events", [])) for row in rows),
            "upgrades": kind["upgrade"], "creates": kind["create"], "posts": kind["post"]}


def compare_proxy(trace):
    issues = []
    for name, pair in trace.items():
        for side, result in pair.items():
            expected_total = 0
            for step, call in result["calls"].items():
                expected = [{"status": 200, "authority": request["headers"]["host"]}
                            for request in call["requests"] if request["kind"] in ("upgrade", "post")]
                expected_total += len(expected)
                if call.get("connects") != expected:
                    issues.append(f"{side}/{name}/{step}: CONNECT did not match the HTTPS/Upgrade requests")
            tunnels = result.get("tunnels", [])
            if len(tunnels) != expected_total or not all(
                row["closed"] and row["status"] == 200 and not row["originCredentialsAtProxy"] for row in tunnels
            ):
                issues.append(f"{side}/{name}: CONNECT count, credential separation or final release")
    return issues


def proxy_fixture(output, install, archive):
    verify_product(archive, install)
    dispatcher = install / "node_modules/@earendil-works/pi-coding-agent" / PRODUCT_DISPATCHER
    with tarfile.open(archive) as published:
        with published.extractfile(f"package/{PRODUCT_DISPATCHER}") as member:
            require(file_hash(dispatcher), hashlib.sha256(member.read()).hexdigest(), PRODUCT_DISPATCHER)
    fixture = (REPO_ROOT / "crates/opi-ai/tests/support/tls_fixtures.rs").read_text(encoding="utf-8")
    paths = []
    for name in ("CERT_SERVER_RSA", "KEY_SERVER_RSA", "CERT_CA"):
        data = re.search(rf"pub const {name}: &str = concat!\((.*?)\);", fixture, re.S).group(1)
        path = output / f"{name}.pem"
        path.write_bytes("".join(json.loads(line) for line in re.findall(r'"[^"\n]+"', data)).encode())
        paths.append(str(path.resolve()))
    cert, key, ca = paths
    return [str(dispatcher.resolve()), cert, key], {"OPI_CODEX_REPLAY_CA": ca, "NODE_EXTRA_CA_CERTS": ca}


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--rust-driver", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--product-install", type=Path)
    parser.add_argument("--product-archive", type=Path)
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("--rounds must be positive")
    if bool(args.product_install) != bool(args.product_archive):
        parser.error("CONNECT replay requires both the pinned product install and its archive")
    snapshot = args.snapshot.resolve(strict=True)
    baseline = verify_baseline(snapshot, [f"packages/ai/src/{unit}.ts" for unit in SOURCES],
                               [("ai", f"{unit}.js") for unit in (*SOURCES, "index")])
    archive = snapshot.parent / "earendil-works-pi-ai-1.6.1.tgz"
    require(file_hash(archive), AI_ARCHIVE, "Pi AI release archive")
    with tarfile.open(archive) as released:
        for relative, digest in baseline["dist"].items():
            entry = f"package/{relative.removeprefix('packages/ai/')}"
            with released.extractfile(entry) as artifact:
                require(hashlib.sha256(artifact.read()).hexdigest(), digest, entry)
    driver = args.rust_driver.resolve(strict=True)
    digest = file_hash(driver)
    args.output.mkdir(parents=True, exist_ok=False)
    extra, env = proxy_fixture(args.output, args.product_install, args.product_archive) if args.product_install else ([], {})
    report = {"schema": 1, "baseline": baseline | {"pi_ai_archive_sha256": AI_ARCHIVE},
              "host": platform.platform(), "rust_driver_sha256": digest,
              "cargo_lock_sha256": file_hash(REPO_ROOT / "Cargo.lock"),
              "observer_sha256": file_hash(OBSERVER), "runner_sha256": file_hash(Path(__file__)),
              "rustc": subprocess.check_output(["rustc", "--version"], text=True).strip(), "rounds": []}
    if extra:
        report["proxy"] = {"product_archive_sha256": file_hash(args.product_archive),
                           "dispatcher_sha256": file_hash(Path(extra[0])), "fixture_ca_sha256": file_hash(Path(env["NODE_EXTRA_CA_CERTS"]))}
    for index in range(1, args.rounds + 1):
        run = run_json(["node", str(OBSERVER), str(snapshot), str(driver), *extra], REPO_ROOT,
                       timeout=120, extra_env=env)
        trace = run.pop("trace")
        raw = args.output / f"round-{index}.json"
        write_json(raw, trace)
        issues = compare(trace)
        if extra:
            issues += compare_proxy(trace)
        report["rounds"].append({"trace": raw.name, "sha256": file_hash(raw), "issues": issues,
                                 "command": run["command"], "observer_stdout_sha256": run["stdout_sha256"],
                                 "observer_stderr": run["stderr"],
                                 **{side: counts(trace, side) for side in ("pi", "rust")}})
        print(f"Round {index}: {len(trace)} scenarios, {len(issues)} comparison failures")
    require(file_hash(driver), digest, "Rust executable during replay")
    write_json(args.output / "report.json", report)
    return int(any(row["issues"] for row in report["rounds"]))


if __name__ == "__main__":
    raise SystemExit(main())
