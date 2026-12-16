#!/usr/bin/env python3
"""Replay Codex continuation and SSE acquisition with two public release consumers."""

import argparse
import json
import platform
import subprocess
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import REPO_ROOT, file_hash, runtime_environment
from codex.replay_codex_profile import verify_files
from codex.replay_codex_transport import AI_ARCHIVE, PRODUCT_DISPATCHER
from auth.replay_radius_profile import verify_product
from sdk.replay_schema_corpus import build_probe, write
from lifecycle.replay_telemetry import require, verify_baseline


ROOT = Path(__file__).resolve().parents[1]
JS = ROOT / "tools/codex/observe_codex_continuation.mjs"
RUST = ROOT / "tools/codex/observe_codex_continuation.rs"
PI_SOURCES = (
    "packages/ai/src/models.ts", "packages/ai/src/session-resources.ts",
    "packages/ai/src/api/openai-codex-responses.ts", "packages/ai/src/api/openai-responses-shared.ts",
    "packages/ai/src/providers/openai-codex.ts",
)
PI_DIST = tuple(("ai", name) for name in (
    "index.js", "models.js", "session-resources.js", "providers/openai-codex.js",
    "api/openai-codex-responses.js", "api/openai-codex-responses.lazy.js", "api/openai-responses-shared.js",
))


def call(step, *, ws=(), sse=(), history=("one",), **options):
    return {"step": step, "session": "target", "transport": "auto", "history": list(history),
            "ws": list(ws), "sse": list(sse), **options}


def warm(**options):
    return call("warm", ws=("seed",), **options)


def follow(step="follow", **options):
    return call(step, history=("one", {"assistant": "warm"}, {"tool": "warm"}, "two"), **options)


def cleanup(session="target"):
    return {"step": "cleanup", "op": "cleanup", "session": session}


def fixture():
    busy = {"status": 503, "headers": {"retry-after": "0.015"}}
    rate = {"status": 429, "headers": {"retry-after-ms": "15", "retry-after": "0.35"}}
    long_rate = {"status": 429, "headers": {"retry-after-ms": "2500"}}
    quota = {**rate, "action": "quota"}
    ok = {"status": 200, "action": "complete"}
    eof = {"action": "eof"}
    cases = {
        **{f"continue-{transport}": [warm(transport=transport), follow(
            ws=("complete",), transport=transport), call(
                "again", ws=("complete",), transport=transport,
                history=("one", {"assistant": "warm"}, {"tool": "warm"}, "two",
                         {"assistant": "follow"}, "three"))]
           for transport in ("auto", "websocket-cached", "websocket")},
        "different-history": [warm(), call("follow", history=("different", {"assistant": "warm"},
                                                              {"tool": "warm"}, "two"), ws=("complete",))],
        "different-options": [warm(), follow(ws=("complete",), system="changed prompt")],
        "done-only-text": [call("warm", ws=("done-text",)), call(
            "follow", ws=("complete",), history=("one", {"assistant": "warm"}, "two"))],
        "continuation-miss": [warm(), follow(ws=("metadata-missing", "complete")), call(
            "again", ws=("complete",), history=("one", {"assistant": "warm"}, {"tool": "warm"},
                                               "two", {"assistant": "follow"}, "three"))],
        "missing-exhausted": [warm(), follow(ws=("missing", "missing")),
                              follow("after", ws=("complete",))],
        "missing-after-text": [warm(), follow(ws=("text-missing", "complete")),
                               follow("after", ws=("complete",))],
        "limit-after-metadata": [warm(), follow(ws=("metadata-limit",)),
                                 follow("after", ws=("complete",))],
        "limit-then-missing": [warm(), follow(ws=("limit", "missing", "complete"))],
        "limit-fallback-history": [warm(), follow(ws=("limit", "limit"), sse=(ok,)),
                                   follow("sticky", sse=(ok,)), cleanup(),
                                   follow("after", ws=("complete",), sse=(ok,))],
        "mixed-budget-fallback": [warm(), follow(ws=("metadata-missing", "limit", "limit"),
                                                 sse=(busy, ok), retries=1)],
        "fallback-default": [call("fault", ws=("eof",), sse=(busy,)),
                             call("sticky", sse=(ok,))],
        "fallback-retry": [call("retry", ws=("eof",), sse=(rate, busy, ok), retries=2),
                           call("sticky", sse=(busy, ok), retries=1)],
        "fallback-exhausted": [call("fault", ws=("limit", "limit"), sse=(busy, rate, busy), retries=2),
                               call("sticky", sse=(ok,))],
        "fallback-bound": [call("fault", ws=("eof",), sse=(long_rate,), retries=2, retry_cap=100)],
        "fallback-network": [call("retry", ws=("eof",), sse=(eof, ok), retries=1)],
        "sessionless-fallback": [call("retry", session=None, ws=("eof",), sse=(busy, ok), retries=1)],
        "fallback-auth": [call("fault", ws=("eof",), sse=({"status": 401}, {"status": 401}), retries=1)],
        "fallback-quota": [call("fault", ws=("eof",), sse=(quota,), retries=1)],
        "explicit-sse": [call("retry", transport="sse", sse=(rate, busy, ok), retries=2)],
        "explicit-sse-quota": [call("fault", transport="sse", sse=(quota,), retries=1)],
        "cancel-retry-ws": [warm(), follow("cancel", ws=("missing",), cancel="missing"),
                            cleanup(), follow("after", ws=("complete",))],
        "cancel-fallback-headers": [call("cancel", ws=("eof",), sse=({"action": "hold-headers"},),
                                         retries=2, cancel="headers"), cleanup(),
                                    call("after", ws=("complete",), sse=(ok,))],
        "cancel-fallback-start": [call("cancel", ws=("eof",), sse=({"status": 200, "action": "hold-body"},),
                                       retries=2, cancel="start"), cleanup(),
                                  call("after", ws=("complete",), sse=(ok,))],
        "cancel-fallback-backoff": [call("cancel", ws=("eof",), sse=(long_rate,),
                                         retries=2, cancel="backoff"), cleanup(),
                                    call("after", ws=("complete",), sse=(ok,))],
    }
    return cases


def ws_frames_fixture():
    def measured(step, **options):
        return call(step, trace_frames=True, check_auth=True, **options)

    def next_turn(step, previous="warm", **options):
        return measured(step, history=("one", {"assistant": previous}, "two"), **options)

    ok = {"status": 200, "action": "complete"}
    managed = {"ChatGPT-Account-ID": "fixture-shadow-account", "Session-ID": "fixture-shadow-session"}
    return {
        "upgrade-headers": [measured("warm", ws=("complete",), headers={"X-Fixture": "caller"},
                                     transform_headers={"X-Fixture": "transformed"})],
        "upgrade-sessionless": [measured("warm", session=None, ws=("complete",))],
        "account-isolation": [measured("warm", ws=("complete",)),
                              next_turn("other", auth="other", expected_auth="other", ws=("complete",)),
                              next_turn("primary", ws=("complete",))],
        "revoked-bearer": [measured("reject", auth="revoked", sse=({"status": 401},)), cleanup(),
                           measured("reopen", ws=("complete",), sse=(ok,))],
        **{f"upgrade-{status}": [measured("reject", upgrade=status, sse=({"status": status},))]
           for status in (403, 408, 429, 504)},
        "upgrade-not-supported": [measured("fallback", upgrade=426, sse=(ok,))],
        "connect-deadline": [measured("timeout", upgrade="hold", connect_ms=250, sse=(ok,))],
        "missing-account": [measured("reject", auth="no-account")],
        "managed-request-headers": [measured("warm", headers={"Authorization": "Bearer fixture-shadow", **managed},
                                             ws=("complete",))],
        "managed-transform-headers": [measured("warm", transform_headers={"Originator": "fixture-shadow"},
                                                ws=("complete",))],
        "interleaved-fragments": [measured("warm", ws=("interleaved-fragmented",)),
                                  next_turn("delta", ws=("interleaved",)),
                                  next_turn("full", ws=("complete",), transport="websocket")],
        "interleaved-tool": [measured("warm", ws=("interleaved-tool",)), *[
            measured(step, history=("one", {"assistant": "warm"}, {"tool": "warm"}, "two"),
                     ws=("complete",), transport=transport)
            for step, transport in (("delta", "websocket-cached"), ("full", "websocket"))]],
        "interleaved-sse": [measured("warm", transport="sse", sse=({"status": 200, "action": "interleaved"},))],
        "cancel-upgrade": [measured("cancel", upgrade="hold", cancel="upgrade"),
                           measured("reopen", ws=("interleaved",))],
        "cancel-interleaved": [measured("warm", ws=("complete",)),
                               next_turn("cancel", ws=("interleaved-hold",), cancel="text"),
                               next_turn("reopen", ws=("interleaved",)), cleanup(),
                               next_turn("after", "reopen", ws=("complete",))],
        "previous-turn-terminal": [measured("warm", ws=("complete",)), next_turn("next", ws=("old-terminal",))],
    }


def signatures_fixture():
    def measured(step, **options):
        return call(step, trace_frames=True, trace_history=True, check_auth=True, **options)

    def saved(*blocks, **source):
        return {"saved": [{"text": text, "signature": signature} for text, signature in blocks], **source}

    def follow_history(*, signatures=None, first=("one",)):
        assistant = {"assistant": "warm"}
        if signatures is not None:
            assistant["signatures"] = signatures
        return (*first, assistant, "two")

    ok = {"status": 200, "action": "complete"}
    sig_input = (
        "import",
        saved(("legacy prefixed", "msg_legacy"), ("legacy unprefixed", "legacy_text"),
              ("legacy 64 ASCII units", "msg_" + "x" * 60),
              ("structured 65 ASCII units", json.dumps({"v": 1, "id": "msg_" + "x" * 61, "phase": "commentary"})),
              ("legacy 64 UTF-16 units", "msg_" + "😃" * 30),
              ("legacy 65 UTF-16 units", "msg_" + "😃" * 30 + "y")),
        "more",
        saved(("structured commentary", '{"phase":"commentary","v":1.0,"id":"msg_commentary"}'),
              ("structured final answer", '{"v":1e0,"id":"msg_final","phase":"final_answer"}'),
              ("structured no phase", '{"v":1,"id":"msg_no_phase"}'),
              ("structured unknown phase", '{"v":1,"id":"msg_future_phase","phase":"future"}'),
              ("structured non-string phase", '{"v":1,"id":"msg_numeric_phase","phase":1}'),
              ("structured empty ID", '{"v":1,"id":"","phase":"commentary"}'),
              ("empty signature", ""), ("no signature", None)),
        "finish",
    )
    obsolete = '{"v":2,"id":"msg_future","phase":"commentary"}'
    rejected_history = ("one", saved(("stored reply", obsolete)), "two")
    normal_history = ("one", {"assistant": "warm"}, "two")
    return {
        "persisted-formats": [measured("apply-ws", ws=("complete",), history=sig_input),
                              measured("apply-sse", transport="sse", sse=(ok,), history=sig_input)],
        "legacy-literals": [measured("apply", ws=("complete",), history=("one", saved(
            ("unknown version", obsolete), ("malformed", '{"v":1,"id":'),
            ("numeric ID", '{"v":1,"id":7}'), ("string version", '{"v":"1","id":"msg_value"}'),
            ("leading space", ' {"v":1,"id":"msg_spaced"}')), "two"))],
        "empty-history-counter": [measured("apply", ws=("complete",), history=(
            "one", {"saved": [{"thinking": "unsigned display only"}]},
            {"saved": []}, {"user": []}, saved(("first unsigned", None), ("second unsigned", "")), "two"))],
        "foreign-signature-provenance": [measured("apply", ws=("complete",), history=("one",
            saved(("other API", '{"v":1,"id":"msg_foreign","phase":"commentary"}'), wire="openai-completions"),
            saved(("no wire provenance", "msg_legacy_without_wire"), wire=None), "two"))],
        "legacy-equivalent-prefix": [measured("warm", ws=("complete",), text_id="legacy_warm", text_phase=None),
                                     measured("next", ws=("complete",),
                                              history=follow_history(signatures=["legacy_warm"]))],
        "structured-equivalent-prefix": [measured("warm", ws=("interleaved",)),
                                         measured("next", ws=("complete",), history=follow_history(signatures=[
                                             '{ "id":"msg_warm_0", "phase":"commentary", "v":1e0 }',
                                             '{"phase":"final_answer","v":1.0,"id":"msg_warm_1"}']))],
        "edited-phase-forces-full": [measured("warm", ws=("interleaved",)),
                                    measured("next", ws=("complete",), history=follow_history(signatures=[
                                        '{"v":1,"id":"msg_warm_0","phase":"final_answer"}', "msg_warm_1"]))],
        "edited-id-forces-full": [measured("warm", ws=("complete",)),
                                 measured("next", ws=("complete",), history=follow_history(signatures=[
                                     '{"v":1,"id":"msg_edited","phase":"final_answer"}']))],
        "removed-signature-forces-full": [measured("warm", ws=("complete",)),
                                          measured("next", ws=("complete",),
                                                   history=follow_history(signatures=[None]))],
        "empty-id-rebased": [measured("warm", ws=("complete",), text_id="", text_phase="commentary"),
                             measured("next", ws=("complete",), history=normal_history)],
        "empty-id-at-index-zero": [measured("warm", ws=("complete",), history=(), text_id="",
                                          text_phase="commentary"),
                                  measured("next", ws=("complete",), history=follow_history(first=()))],
        "return-to-original-model": [measured("warm", ws=("interleaved",)),
                                     measured("other", ws=("complete",), model="gpt-5.4-mini", history=normal_history),
                                     measured("return", ws=("complete",), history=(*normal_history,
                                              {"assistant": "other"}, "three")),
                                     measured("next", ws=("complete",), history=(*normal_history,
                                              {"assistant": "other"}, "three", {"assistant": "return"}, "four"))],
        "protocol-detour": [measured("warm", ws=("interleaved",)),
                            measured("chat", protocol="chat", transport="sse", sse=(ok,), history=normal_history),
                            measured("return", ws=("complete",), history=(*normal_history,
                                     {"assistant": "chat"}, "three")),
                            cleanup(), measured("reopen", ws=("complete",), history=(*normal_history,
                                                {"assistant": "chat"}, "three"))],
        "ordinary-websocket-to-cached": [measured("warm", ws=("complete",), transport="websocket"),
                                         measured("next", ws=("complete",), history=normal_history)],
        "default-transport": [measured("warm", ws=("complete",), transport=None),
                              measured("next", ws=("complete",), transport=None, history=normal_history)],
        "uncached-detour": [measured("warm", ws=("complete",)),
                           measured("plain", ws=("complete",), transport="websocket", history=normal_history),
                           measured("sse", transport="sse", sse=(ok,), history=normal_history),
                           measured("next", ws=("complete",), history=(*normal_history,
                                    {"assistant": "plain"}, "three"))],
        "continuation-rejection": [measured("warm", ws=("interleaved",)),
                                   measured("next", ws=("metadata-missing", "complete"), history=normal_history)],
        "rejected-historical-id-sse": [measured("rejected", transport="sse", sse=(ok,),
                                               history=rejected_history, reject_id=obsolete),
                                      measured("reopen", transport="sse", sse=(ok,), history=(
                                          "one", saved(("stored reply", "msg_repaired")), {"assistant": "rejected"}, "two"))],
        "rejected-historical-id-ws": [measured("rejected", ws=("complete",), history=rejected_history, reject_id=obsolete),
                                     measured("reopen", ws=("complete",), history=(
                                         "one", saved(("stored reply", "msg_repaired")), {"assistant": "rejected"}, "two"))],
        "rejected-id-after-text": [measured("rejected", ws=("complete",), history=rejected_history,
                                           reject_id=obsolete, reject_after_text=True),
                                   measured("reopen", ws=("complete",), history=(
                                       "one", saved(("stored reply", "msg_repaired")), {"assistant": "rejected"}, "two"))],
        "cancel-signed-history": [measured("warm", ws=("interleaved",)),
                                  measured("cancel", ws=("interleaved-hold",), history=normal_history, cancel="text"),
                                  measured("reopen", ws=("complete",), history=(
                                      "one", {"assistant": "warm"}, {"assistant": "cancel"}, "two"))],
    }


def mixed_ws_fixture():
    def mixed(step, action="complete", **options):
        return call(step, ws=(action,), check_auth=True, trace_frames=True, trace_mixed=True, **options)

    tool_turn = ("one", {"assistant": "warm"}, {"tool": "warm"}, "two")
    plain_turn = ("one", {"assistant": "warm"}, "two")
    return {
        "ordered-mixed-continuation": [mixed("warm", "mixed-ordered"),
                                       mixed("delta", history=tool_turn),
                                       mixed("full", history=tool_turn + ({"assistant": "delta"}, "three"),
                                             transport="websocket")],
        "burst-deltas": [mixed("apply", "mixed-burst-deltas")],
        "burst-tool-before-terminal": [mixed("warm", "mixed-burst-tool"), mixed("delta", history=plain_turn),
                                       mixed("full", history=plain_turn + ({"assistant": "delta"}, "three"),
                                             transport="websocket")],
        "burst-tool-end-before-terminal": [mixed("apply", "mixed-burst-tool-end")],
        "burst-binary-terminal": [mixed("apply", "mixed-burst-terminal")],
        "binary-bom": [mixed("apply", "mixed-bom")],
        "text-bom": [mixed("apply", "mixed-text-bom")],
        "empty-messages": [mixed("apply", "mixed-empty")],
        "binary-utf8-replacement": [mixed("apply", "mixed-replacement")],
        "bad-binary-before-output": [mixed("bad", "mixed-bad-first"),
                                     mixed("reopen", history=("one", {"assistant": "bad"}, "two"))],
        "bad-binary-after-output": [mixed("bad", "mixed-bad-after"),
                                    mixed("reopen", history=("one", {"assistant": "bad"}, "two"))],
        "bad-binary-before-text-terminal": [mixed("bad", "mixed-burst-bad")],
        "double-binary-bom": [mixed("bad", "mixed-double-bom")],
        "double-text-bom": [mixed("bad", "mixed-double-text-bom")],
        "whitespace-is-not-json": [mixed("bad", "mixed-whitespace")],
        **{f"cancel-{mode}": [mixed("warm", "mixed-ordered"),
                              mixed("cancel", f"mixed-hold-{mode}", history=tool_turn, cancel=cancel),
                              mixed("reopen", history=tool_turn + ({"assistant": "cancel"}, "three")),
                              mixed("again", history=tool_turn + ({"assistant": "cancel"}, "three",
                                                                  {"assistant": "reopen"}, "four"))]
           for mode, cancel in (("fragment", "peer"), ("text", "text"))},
    }


def connect_retry_fixture():
    busy = {"status": 503, "headers": {"retry-after": "0.015"}}
    rate = {"status": 429, "headers": {"retry-after-ms": "15"}}
    ok = {"status": 200, "action": "complete"}
    cases = fixture()
    # The fixture's retry hint is 2.5 s. Keep the canceled call's peer and
    # consumer alive past that deadline so a detached retry can be observed.
    cases["cancel-fallback-backoff"][0]["observe_after_ms"] = 2_750
    return cases | {
        "proxy-refused-upgrade": [call("retry", proxy_refusal=True, sse=(busy, ok), retries=1)],
        "cancel-proxy-upgrade": [call("cancel", upgrade="hold", cancel="upgrade"), cleanup(),
                                 call("after", ws=("complete",))],
        "cancel-second-post": [call("cancel", ws=("eof",), sse=(rate, {"action": "hold-headers"}),
                                    retries=2, cancel="headers"), cleanup(),
                               call("after", ws=("complete",), sse=(ok,))],
    }


SUITES = {"continuation": fixture, "ws-frames": ws_frames_fixture, "signatures": signatures_fixture,
          "mixed-ws": mixed_ws_fixture, "connect-retry": connect_retry_fixture}


def bind_proxy(args, snapshot, baseline, command, env):
    installation = args.product_install.resolve(strict=True)
    archive = args.product_archive.resolve(strict=True)
    verify_product(archive, installation)
    files = verify_files(installation, "pi-coding-agent", archive, (PRODUCT_DISPATCHER,))
    dispatcher = installation / "node_modules/@earendil-works/pi-coding-agent" / PRODUCT_DISPATCHER
    tls = args.fixture_tls.resolve(strict=True)
    cert, key, ca = (tls / item for item in ("origin.pem", "origin-key.pem", "ca.pem"))
    ai_archive = snapshot.parent / "earendil-works-pi-ai-1.6.1.tgz"
    require(file_hash(ai_archive), AI_ARCHIVE, "Pi AI release archive")
    require(verify_files(snapshot.parent, "pi-ai", ai_archive, tuple(f"dist/{entry}" for _, entry in PI_DIST)),
            {name.removeprefix("packages/ai/"): digest for name, digest in baseline["dist"].items()},
            "observer distribution matches published AI archive")
    command.extend(str(path) for path in (dispatcher, cert, key))
    env["NODE_EXTRA_CA_CERTS"] = str(ca)
    return {"ai_archive_sha256": AI_ARCHIVE, "product_archive_sha256": file_hash(archive),
            "dispatcher": files, "product_lock_sha256": file_hash(installation / "package-lock.json"),
            "ca": str(ca), "tls": {path.name: file_hash(path) for path in (cert, key, ca)},
            "undici": json.loads((installation / "node_modules/undici/package.json").read_bytes())["version"]}


def replay(args):
    output = args.output.resolve()
    output.mkdir()
    snapshot = args.snapshot.resolve(strict=True)
    signature_sources = (
        "api/transform-messages", "utils/hash", "api/openai-completions", "api/openai-completions.lazy",
    )
    sources, dist = PI_SOURCES, PI_DIST
    if args.suite == "signatures":
        sources += tuple(f"packages/ai/src/{name}.ts" for name in signature_sources)
        dist += tuple(("ai", f"{name}.js") for name in signature_sources)
    via_proxy = args.suite == "connect-retry"
    if via_proxy:
        sources += ("packages/coding-agent/src/core/http-dispatcher.ts", "packages/ai/src/utils/node-http-proxy.ts")
    baseline = verify_baseline(snapshot, sources, dist)
    candidate = None if args.pi_only else build_probe(
        args.cargo_log, output, source=RUST, release=True, stem="observe-codex-continuation",
        externs=frozenset({"opi_ai", "serde_json", "serde", "futures_util", "tokio", "tokio_util"}),
        cargo_native_links=args.suite != "continuation",
    )
    specs = SUITES[args.suite]()
    if args.scenario:
        specs = {name: specs[name] for name in args.scenario}
    manifest = output / "cases.json"
    write(manifest, specs)
    command = ["node", str(JS), str(snapshot), candidate["exe"] if candidate else "-", str(manifest)]
    env = runtime_environment()
    proxy = bind_proxy(args, snapshot, baseline, command, env) if via_proxy else None
    rounds = []
    for index in range(1, args.rounds + 1):
        trace = output / f"round-{index}.json"
        with trace.open("xb") as stdout, trace.with_suffix(".stderr").open("xb") as stderr:
            run = subprocess.run(command, cwd=REPO_ROOT, env=env,
                                 stdout=stdout, stderr=stderr, timeout=150)
        require(run.returncode, 0, f"loopback observer (see {trace.with_suffix('.stderr')})")
        require(set(json.loads(trace.read_bytes())), set(specs), f"round {index} scenario names")
        rounds.append({"trace": trace.name, "sha256": file_hash(trace)})
        print(f"round {index}: {len(specs)} Codex scenarios ({'Pi' if args.pi_only else 'paired'})", flush=True)
    if candidate:
        require(file_hash(Path(candidate["exe"])), candidate["sha256"], "unchanged release consumer")
    sources = [JS, RUST, Path(__file__).resolve(), ROOT / "codex/compare_codex_continuation.py",
               ROOT / "codex/replay_codex_transport.py", manifest, REPO_ROOT / "Cargo.lock",
               REPO_ROOT / "crates/opi-ai/tests/data/codex-terminal.json",
               *[REPO_ROOT / "crates/opi-ai/src" / name for name in (
                   "api/openai_codex_responses.rs", "transport/codex.rs", "models/prepared_call.rs",
                   "api/shared/openai_responses.rs", "callbacks.rs", "errors.rs", "retry.rs", "codex_resources.rs",
                   "http.rs")]]
    js_ws = snapshot / "node_modules/ws"
    baseline["ws"] = {"version": json.loads((js_ws / "package.json").read_bytes())["version"],
                      "wrapper_sha256": file_hash(js_ws / "wrapper.mjs")}
    if args.suite == "ws-frames":
        sources.extend([ROOT / "codex/compare_codex_ws_frames.py", REPO_ROOT / "crates/opi-ai/src/ws.rs"])
    if args.suite == "signatures":
        sources.extend([ROOT / "codex/compare_codex_signatures.py", *[REPO_ROOT / "crates/opi-ai/src" / name for name in (
            "api/openai_completions.rs", "types/message.rs", "replay.rs", "identity.rs",
        )]])
    if args.suite == "mixed-ws":
        sources.extend([ROOT / "codex/compare_codex_mixed_ws.py", js_ws / "lib/sender.js", js_ws / "lib/receiver.js",
                        REPO_ROOT / "crates/opi-ai/src/ws/frame.rs", REPO_ROOT / "crates/opi-ai/src/ws/io.rs"])
    if proxy:
        sources.extend([ROOT / "tools/codex_connect_proxy.mjs", ROOT / "codex/compare_codex_connect_retry.py",
                        REPO_ROOT / "crates/opi-ai/src/ws.rs", REPO_ROOT / "crates/opi-ai/src/tls/mod.rs"])
    write(output / "report.json", {"baseline": baseline, "candidate": candidate, "command": command, "suite": args.suite,
          **({"proxy": proxy} if proxy else {}), "platform": platform.platform(), "rounds": rounds, "sources": {
              str(source): file_hash(source) for source in sources}})


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("snapshot", type=Path)
    parser.add_argument("cargo_log", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--observe-only", action="store_true", help="permit one diagnostic round or a subset")
    parser.add_argument("--suite", choices=SUITES, default="continuation")
    parser.add_argument("--pi-only", action="store_true", help="observe the published Pi SDK without a Rust candidate")
    parser.add_argument("--scenario", action="append")
    parser.add_argument("--product-install", type=Path)
    parser.add_argument("--product-archive", type=Path)
    parser.add_argument("--fixture-tls", type=Path)
    args = parser.parse_args()
    if args.rounds < (1 if args.observe_only else 3) or (args.scenario and not args.observe_only):
        parser.error("formal replay requires at least three rounds and the full scenario matrix")
    proxy_inputs = (args.product_install, args.product_archive, args.fixture_tls)
    if args.suite == "connect-retry" and not all(proxy_inputs):
        parser.error("CONNECT replay requires product install, archive and fixture TLS")
    if args.suite != "connect-retry" and any(proxy_inputs):
        parser.error("proxy inputs require --suite connect-retry")
    cases = SUITES[args.suite]()
    if args.scenario and (unknown := set(args.scenario) - cases.keys()):
        parser.error(f"unknown scenarios for {args.suite}: {', '.join(sorted(unknown))}")
    replay(args)
