"""Grade the complete CLI replay against three clean Pi baselines and the Rust controls."""

from __future__ import annotations

import argparse
from hashlib import sha256
import json
from pathlib import Path
import re
from urllib.parse import quote
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash
from sdk.prepare_full_pi_cli import BUN_REVISION, COMPILER_FLAGS, ENTRY, REGISTRARS, WORKERS
from sdk.replay_full_pi_cli import (
    ANSI, ANTHROPIC, API_KEY, AWS_ACCESS_KEY, AWS_BEARER, BEDROCK, CASES, CASES_BY_ID,
    LEGACY, OAUTH, PROMPT, RAW_BEARER, SYSTEM,
)
from hosts.replay_host_first_use import write
from lifecycle.replay_telemetry import PI_REVISION, require


MANAGED = "You are Claude Code, Anthropic's official CLI for Claude."
LEGACY_IDS = {LEGACY, "claude-sonnet-4-5-20250514", "claude-opus-4-20250514"}
PROVIDERS = ("anthropic", "amazon-bedrock")
PI_PREFIX = ["session", "agent_start", "turn_start", "message_start", "message_end",
             "message_start", "message_end", "message_start"]
PI_END = ["message_end", "turn_end", "agent_end", "agent_settled"]
RUST_PREFIX = ["session_header", "StartupDiagnostics", "AgentStart", "TurnStart"]
RUST_END = ["MessageEnd", "TurnEnd", "AgentEnd", "session_summary"]
OAUTH_MODULES = ("anthropic", "github-copilot", "kimi-coding", "meta", "openai-chatgpt",
                 "openai-codex", "openrouter", "radius", "xai")
EXITS = {
    "pi": {"missing-auth": 1, "denied-text": 1, "dotenv": 1},
    "rust": {"missing-auth": 3, "unknown-model": 2, "denied-text": 3, "denied-json": 3, "stream-error": 4},
}


def read(path):
    return json.loads(path.read_bytes())


def listed(trace, label):
    rows = {}
    for line in ANSI.sub("", trace["stdout"]).splitlines():
        columns = line.split()
        if columns and columns[0] in PROVIDERS:
            provider, model, *fields = columns
            require(fields != [], True, f"{label} model row")
            models = rows.setdefault(provider, {})
            require(model in models, False, f"{label} duplicate {provider}/{model}")
            models[model] = " ".join(fields)
    return rows


def check_listing(runtime, case, trace, label):
    rows = listed(trace, label)
    anthropic = rows.get("anthropic", {})
    bedrock = rows.get("amazon-bedrock", {})
    has_anthropic = case.id in {"list-ambient", "list-raw-anthropic"}
    has_bedrock = case.id in {"list-ambient", "list-sigv4"}
    require(len(anthropic), (18 if runtime == "pi" else 21) if has_anthropic else 0, f"{label} Anthropic rows")
    require(len(bedrock), 208 if has_bedrock else 0, f"{label} Bedrock rows")
    require(ANTHROPIC in anthropic, has_anthropic, f"{label} released Anthropic model")
    require(BEDROCK in bedrock, has_bedrock, f"{label} released Bedrock model")
    require(LEGACY_IDS & set(anthropic), LEGACY_IDS if has_anthropic and runtime == "rust" else set(),
            f"{label} legacy ids")
    if not rows:
        marker = "No models available" if runtime == "pi" else "openai-codex"
        require(marker in trace["stdout"], True, f"{label} no-auth listing")
    return rows


def check_wire(runtime, case, row, label):
    h, body = row["headers"], row["body"]
    raw = row["bodyUtf8"].encode("utf-8")
    require(json.loads(raw), body, f"{label} actual JSON bytes")
    require((row["method"], int(h["content-length"]), h["content-type"]),
            ("POST", len(raw), "application/json"), f"{label} HTTP envelope")
    status = 401 if case.reply == "denied" else 200
    require(row["status"], status, f"{label} response status")
    fallback_model = runtime == "pi" and case.id in {"unknown-model", "legacy-raw-anthropic"}
    managed = case.auth in {"oauth", "stored"}
    system = body["system"]
    if case.provider == "amazon-bedrock":
        path = f"/model/{quote(BEDROCK, safe='')}/converse-stream"
        require((row["path"], row["responseType"]), (path, "application/vnd.amazon.eventstream"),
                f"{label} Bedrock protocol")
        if case.auth == "sigv4":
            date = h["x-amz-date"][:8]
            match = re.fullmatch(
                rf"AWS4-HMAC-SHA256 Credential={AWS_ACCESS_KEY}/{date}/us-east-1/bedrock/aws4_request, ?"
                r"SignedHeaders=([^,]+), ?Signature=[0-9a-f]{64}", h.get("authorization", ""),
            )
            require(match is not None, True, f"{label} SigV4 scope and syntax")
            signed = match[1].split(";")
            require({"host", "content-type", "x-amz-content-sha256", "x-amz-date"} <= set(signed) <= set(h),
                    True, f"{label} SigV4 signed headers")
            require(h.get("x-amz-content-sha256"), sha256(raw).hexdigest(), f"{label} signed body digest")
        else:
            require(h.get("authorization"), f"Bearer {AWS_BEARER}", f"{label} Bedrock bearer")
        require(h.get("x-api-key"), None, f"{label} Bedrock key header")
        require(body, {"system": system, "inferenceConfig": {"maxTokens": 64000},
                       "messages": [{"role": "user", "content": [{"text": PROMPT}, {"cachePoint": {"type": "default"}}]}]},
                f"{label} Bedrock body")
        require(system, [{"text": system[0]["text"]}, {"cachePoint": {"type": "default"}}], f"{label} Bedrock system blocks")
    else:
        require((row["path"], h["anthropic-version"]), ("/v1/messages?beta=true", "2023-06-01"),
                f"{label} Anthropic protocol")
        require(row["responseType"], "application/json" if status == 401 else "text/event-stream",
                f"{label} Anthropic response type")
        bearer = OAUTH if managed else RAW_BEARER if case.auth in {"raw", "raw-only"} else None
        require((h.get("authorization"), h.get("x-api-key")),
                (f"Bearer {bearer}", None) if bearer else (None, API_KEY), f"{label} Anthropic auth")
        beta = ("claude-code-20250219,oauth-2025-04-20" if managed else
                "mid-conversation-output-config-2026-07-01,thinking-binding-controls-2026-08-01" if fallback_model else None)
        require((h.get("anthropic-beta"), h.get("x-app")), (beta, "cli" if managed else None),
                f"{label} Anthropic beta and subscription identity")
        require(h.get("anthropic-dangerous-direct-browser-access"), "true" if managed or runtime == "pi" else None,
                f"{label} Anthropic browser header")
        cache = {"type": "ephemeral"}
        content = [{"type": "text", "text": PROMPT, "cache_control": cache}]
        messages = [{"role": "user", "content": content}]
        expected = {
            "model": case.model, "system": system, "messages": messages, "stream": True,
            "max_tokens": 8192 if case.model == LEGACY else 64000, "thinking": {"type": "disabled"},
        }
        if fallback_model:
            low = {"effort": "low"}
            messages.append({"role": "system", "content": [], "output_config": low})
            expected.update(max_tokens=128000, thinking={"type": "adaptive", "display": "summarized",
                            "block_binding": {"prefix_mismatch_behavior": "drop_block"}}, output_config=low)
        require(body, expected, f"{label} Anthropic body")
        blocks = ([{"type": "text", "text": MANAGED, "cache_control": cache}] if managed else []) + [
            {"type": "text", "text": system[-1]["text"], "cache_control": cache},
        ]
        require(system, blocks, f"{label} Anthropic system blocks")
    instructions = system[0 if case.provider == "amazon-bedrock" else -1]["text"]
    require(SYSTEM in instructions, True, f"{label} supplied instructions")
    require(instructions.startswith(SYSTEM if runtime == "pi" else "You are opi,"), True, f"{label} CLI preamble")
    return {"path": row["path"], "status": status, "messages": body["messages"], "response": row["responseHex"],
            "auth": case.auth, "cap": body.get("max_tokens", body.get("inferenceConfig", {}).get("maxTokens"))}


def check_events(runtime, case, trace, label):
    rows = [json.loads(line) for line in trace["stdout"].splitlines()]
    is_pi = runtime == "pi"
    events = [row.get("event", row) for row in rows]
    sequence = [event["type"] for event in events]
    missing = case.id == "missing-auth"
    denied = case.reply == "denied"
    broken = case.reply == "stream-error"
    if missing:
        require(sequence, ["session"] if is_pi else RUST_PREFIX + ["AgentEnd", "session_summary", "CredentialNeeded"],
                f"{label} missing-credential phase")
        return {"sequence": sequence}

    if is_pi:
        count = 0 if denied else 2 if broken else 3
        require(sequence, PI_PREFIX + ["message_update"] * count + PI_END, f"{label} Pi terminal sequence")
        updates = [event["assistantMessageEvent"] for event in events if event["type"] == "message_update"]
        kinds = [] if denied else ["text_start", "text_delta"] if broken else ["text_start", "text_delta", "text_end"]
        require([update["type"] for update in updates], kinds, f"{label} Pi text phases")
        history = events[-2]["messages"]
        message = events[-4]["message"]
        require(events[-1]["aborted"], False, f"{label} settled")
        require((message["api"], message["provider"]),
                ("bedrock-converse-stream" if case.provider == "amazon-bedrock" else "anthropic-messages", case.provider),
                f"{label} Pi assistant identity")
    else:
        expected = (RUST_PREFIX + RUST_END + ["CredentialRevoked"] if denied else
                    RUST_PREFIX + ["MessageStart", "MessageUpdate"] + RUST_END)
        require(sequence, expected, f"{label} Rust terminal sequence")
        updates = [event["assistant_event"] for event in events if event["type"] == "MessageUpdate"]
        require([update["type"] for update in updates], [] if denied else ["text_delta"], f"{label} Rust text phases")
        history = events[sequence.index("AgentEnd")]["messages"]
        message = events[sequence.index("MessageEnd")]["message"]
        require((message["api"], message["provider"]),
                ("Anthropic", "bedrock" if case.provider == "amazon-bedrock" else case.provider),
                f"{label} Rust assistant compatibility identity")

    require([update["delta"] for update in updates if update["type"] == "text_delta"],
            [] if denied else ["Hello"], f"{label} actual streamed text")
    require([msg["role"] for msg in history], ["system", "user", "assistant"] if is_pi else ["user", "assistant"],
            f"{label} history order")
    require(history[-2]["content"], [{"type": "text", "text": PROMPT}], f"{label} user history")
    require(history[-1], message, f"{label} terminal history")
    reason_key, id_key = ("stopReason", "responseId") if is_pi else ("stop_reason", "response_id")
    flow = "error" if denied or broken else "stop"
    rid = None if denied or case.provider == "amazon-bedrock" else "msg_fixture"
    require((message["model"], message[reason_key], message.get(id_key)), (case.model, flow, rid), f"{label} terminal identity")
    text = "" if denied else "Hello"
    require(message["content"], [{"type": "text", "text": text}] if text else [], f"{label} final text")
    usage = message["usage"]
    keys = ("input", "output", "cacheRead", "cacheWrite") if is_pi else (
        "input_tokens", "output_tokens", "cache_read_tokens", "cache_write_tokens")
    tokens = [usage[key] for key in keys]
    require(tokens, [0 if denied else 10, 0 if denied or broken else 5, 0, 0], f"{label} terminal usage")
    if not is_pi:
        summary = events[sequence.index("session_summary")]
        require(summary["model"], f"{case.provider}:{case.model}", f"{label} canonical summary identity")
        require([summary["tokens"][key] for key in ("input", "output", "cache_read", "cache_write")],
                tokens, f"{label} summary usage")
        require(summary["provider_turns"], 1, f"{label} summary provider turns")
        cost = (summary.get("cost_usd") or {}).get("total", 0)
    else:
        cost = usage["cost"]["total"]
    return {"sequence": sequence, "text": text, "tokens": tokens, "cost": cost, "reason": flow, "responseId": rid}


def observe(runtime, case, trace):
    label = f"{runtime}/{case.id}"
    require(trace["case"], case.id, f"{label} trace identity")
    require(trace["exit"], EXITS[runtime].get(case.id, 0), f"{label} exit")
    stdout, stderr = ANSI.sub("", trace["stdout"]), ANSI.sub("", trace["stderr"])
    require("unexpected fixture preload" in stderr, False, f"{label} cwd bunfig autoload")
    require(all(secret not in stdout + stderr for secret in (API_KEY, RAW_BEARER, OAUTH, AWS_BEARER)),
            True, f"{label} output keeps credentials out")
    has_wire = case.command == "prompt" and case.id not in {
        "missing-auth", "dotenv" if runtime == "pi" else "unknown-model",
    }
    require(len(trace["wire"]), int(has_wire), f"{label} request count")
    wire = check_wire(runtime, case, trace["wire"][0], label) if has_wire else None
    result = {"exit": trace["exit"], "wire": wire, "stderrFirstLine": stderr.splitlines()[0] if stderr else ""}
    if case.command == "version":
        version = "opi 0.8.4" if runtime == "rust" else "0.0.0" if case.layout == "binary-only" else "1.6.1"
        require(stdout.strip(), version, f"{label} version")
        result["version"] = version
    elif case.command == "help":
        for flag in ("--version", "--list-models", "--offline", "--model", "--no-tools"):
            require(flag in stdout, True, f"{label} documents {flag}")
        result["helpSha256"] = sha256(stdout.encode()).hexdigest()
    elif case.command == "list":
        result["models"] = check_listing(runtime, case, trace, label)
    elif case.mode == "text":
        require(stdout, ("Hello\n" if runtime == "pi" else "Hello") if result["exit"] == 0 else "",
                f"{label} print output")
    elif has_wire or case.id == "missing-auth":
        result["events"] = check_events(runtime, case, trace, label)

    marker = {
        "pi": {"missing-auth": "No API key found", "dotenv": "No API key found", "denied-text": "401 ",
               "unknown-model": "Using custom model id", "legacy-raw-anthropic": "Using custom model id"},
        "rust": {"missing-auth": "credential needed", "unknown-model": "unknown model",
                 "denied-text": "credential revoked", "denied-json": "credential revoked", "stream-error": "provider stream failed"},
    }[runtime].get(case.id)
    if marker:
        require(marker in stderr, True, f"{label} diagnostic")
    return result


def compare_case(case, pi, rust):
    label = case.id
    if "models" in pi:
        p, r = pi["models"], rust["models"]
        require(sorted(set(r.get("amazon-bedrock", {})) ^ set(p.get("amazon-bedrock", {}))),
                [], f"{label} Bedrock model ids")
        require(sorted((set(r.get("anthropic", {})) - LEGACY_IDS) ^ set(p.get("anthropic", {}))),
                [], f"{label} Anthropic model ids")
    if pi["wire"] and rust["wire"]:
        if case.model == LEGACY:
            require(rust["wire"]["path"], pi["wire"]["path"], f"{label} legacy model route")
        else:
            require(rust["wire"], pi["wire"], f"{label} wire contract")
    if pi.get("events") and rust.get("events") and case.id != "missing-auth":
        for key in ("text", "tokens", "reason", "responseId"):
            require(rust["events"][key], pi["events"][key], f"{label} terminal {key}")
        if case.model != LEGACY:
            require(abs(rust["events"]["cost"] - pi["events"]["cost"]) < 1e-12, True, f"{label} cost")


def captures(root, runtime):
    identity = read(root / "program.json")
    require(identity["runtime"], runtime, f"{root} runtime")
    rounds = sorted(path for path in root.iterdir() if path.is_dir())
    require([path.name for path in rounds], ["r1", "r2", "r3"], f"{root} independent rounds")
    views = []
    for directory in rounds:
        records = {path.stem: read(path) for path in directory.glob("*.json")}
        require(set(records), set(CASES_BY_ID), f"{directory} complete CLI cases")
        require(records["denied-text"]["wire"][0]["body"], records["after-denied-text"]["wire"][0]["body"],
                f"{directory} first reopened call in the same profile")
        views.append({case.id: observe(runtime, case, records[case.id]) for case in CASES})
    for view in views[1:]:
        for case in CASES:
            require(view[case.id], views[0][case.id], f"{root}/{case.id} repeatability")
    return identity, views


def release_inputs(root, identity):
    prepared = read(root / "programs.json")
    require(identity, prepared, "Pi capture bound to built release")
    require((prepared["piRevision"], prepared["bun"]["revision"]), (PI_REVISION, BUN_REVISION), "release and Bun")
    require(all(flag in prepared["buildCommand"] for flag in COMPILER_FLAGS), True, "release compiler flags")
    graph = root / "bundle-graph.json"
    require(file_hash(graph), prepared["buildGraphSha256"], "Bun build graph bytes")
    entries = read(graph)["outputs"].values()
    require({entry.get("entryPoint") for entry in entries}, {ENTRY, *WORKERS}, "full CLI and worker entrypoints")
    main = next(entry for entry in entries if entry.get("entryPoint") == ENTRY)
    inputs = tuple(main["inputs"])
    for name in (*REGISTRARS, *(f"dist/auth/oauth/{provider}.js" for provider in OAUTH_MODULES)):
        require(any(path.endswith(f"/pi-ai/{name}") for path in inputs), True, f"Bun embedded {name}")
    require(any(path.endswith("/quickjs-wasi/quickjs.wasm") for path in inputs), True, "Bun embedded worker runtime asset")
    require((root / "install").exists(), False, "installed module graph absent at runtime")
    for relative, expected in prepared["release"].items():
        require(file_hash(root / "release" / relative), expected, f"release file {relative}")
    target_sha = prepared["bun"]["targetRuntimeSha256"]
    if not target_sha:
        target_sha = file_hash(root / "home/.bun/install/cache" / f"{prepared['target']}-v1.4.4")
    return {"binarySha256": prepared["binary"]["sha256"], "targetBunSha256": target_sha,
            "embeddedOAuthModules": OAUTH_MODULES, "buildGraphSha256": prepared["buildGraphSha256"],
            "npmArchiveSha256": prepared["npmArchiveSha256"], "npmLockSha256": prepared["npmLockSha256"]}


def compare(args):
    baseline, upstream = captures(args.baseline, "pi")
    pi, pi_runs = captures(args.pi, "pi")
    rust, rust_runs = captures(args.rust, "rust")
    require(pi, baseline, "same Pi binary and host")
    require(rust["platform"], pi["platform"], "same host pairing")
    require(pi_runs, upstream, "Pi paired observations match the three baselines")
    release = release_inputs(args.pi_build, pi["identity"])
    for left, right in zip(pi_runs, rust_runs, strict=True):
        for case in CASES:
            compare_case(case, left[case.id], right[case.id])

    before = read(args.before / "program.json")
    require((before["runtime"], before["platform"]), ("rust", rust["platform"]), "before release on the same host")
    require(before["identity"]["binarySha256"] != rust["identity"]["binarySha256"], True, "separate Rust releases")
    old = {path.stem: read(path) for path in (args.before / "r1").glob("*.json")}
    old_rows = listed(old["list-ambient"], "before ambient credentials")
    require(set(old_rows), {"anthropic"}, "before the Bedrock bearer lists no models")
    require(set(old_rows["anthropic"]), LEGACY_IDS, "before Anthropic only legacy models")
    require(listed(old["list-raw-anthropic"], "before raw Anthropic"), {}, "before raw bearer unavailable in model list")
    for name, code in (("anthropic-key", 2), ("legacy-raw-anthropic", 3)):
        record = old[name]
        require((record["exit"], record["wire"]), (code, []), f"before {name} rejected before sending")
    require((old["bare-bedrock-bearer"]["exit"], len(old["bare-bedrock-bearer"]["wire"])), (0, 1),
            "before Bedrock bearer dispatch already worked")
    write(args.output, {
        "result": "paired-pass-with-differences", "platform": rust["platform"], "piRelease": release,
        "rustBeforeSha256": before["identity"]["binarySha256"], "rustAfterSha256": rust["identity"]["binarySha256"],
        "piBaselineRounds": len(upstream), "pairedRounds": len(pi_runs), "scenarios": len(CASES),
        "pairedRequests": {runtime: sum(bool(result["wire"]) for run in runs for result in run.values())
                           for runtime, runs in (("pi", pi_runs), ("rust", rust_runs))},
        "observed": {case.id: {runtime: run[0][case.id] for runtime, run in (("pi", pi_runs), ("rust", rust_runs))}
                     for case in CASES},
    })


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for flag in ("baseline", "pi", "pi-build", "rust", "before", "output"):
        parser.add_argument(f"--{flag}", required=True, type=Path)
    try:
        compare(parser.parse_args())
    except (ValueError, KeyError, OSError) as error:
        parser.exit(2, f"{error}\n")
