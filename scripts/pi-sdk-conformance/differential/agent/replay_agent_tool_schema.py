"""Pair Agent tool normalization, authority, and provider Schema requests."""

from __future__ import annotations

import argparse
from base64 import urlsafe_b64encode
from copy import deepcopy
import json
from pathlib import Path
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash, require, run_json
from agent.compare_agent_tool_schema import compare, verify_mutations
from pi_source import agent_arguments, agent_target, check_agent_target, selected_cases
from rust_probe import build_probe


TOOLS = REPO_ROOT / DIFFERENTIAL_PATH / "tools"
FIXTURE = FIXTURE_DIR / "agent-tool-schema.json"
ROUTES = FIXTURE_DIR / "wire-q05.json"
CHAT = "openai-chat-sse"
RESPONSES = "openai-responses-sse"
ANTHROPIC = "anthropic-messages-sse"
BEDROCK = "bedrock-converse-stream"
GOOGLE = {"gemini-generate-content-sse", "vertex-express-sse"}
PI_MESSAGES = "pi-messages-sse"
PUBLISHED_SOURCES = (
    "packages/agent/src/agent.ts", "packages/agent/src/agent-loop.ts",
    "packages/ai/src/utils/validation.ts", "packages/ai/src/api/constrained-sampling.ts",
    "packages/ai/src/api/google-shared.ts", "packages/ai/src/api/anthropic-messages.ts",
    "packages/ai/src/api/bedrock-converse-stream.ts",
    "packages/ai/src/providers/azure.ts", "packages/ai/src/providers/openrouter.ts",
)


def write_json(path: Path, value) -> None:
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def plan() -> list[dict]:
    fixture = json.loads(FIXTURE.read_text("utf-8"))
    routes = json.loads(ROUTES.read_text("utf-8"))["routes"]
    aliases = {
        "azure-catalog-chat-sse": routes[CHAT] | {
            "provider": "azure", "model": "deepseek-v4-pro", "profile": "azure",
            "suffix": "/openai/v1", "rust_suffix": "/openai/v1", "path": "/openai/v1/chat/completions",
        },
        "openrouter-chat-sse": routes[CHAT] | {
            "provider": "openrouter", "model": "openai/gpt-4o",
            "suffix": "/api/v1", "rust_suffix": "/api", "path": "/api/v1/chat/completions",
        },
        "openrouter-anthropic-sse": routes[ANTHROPIC] | {
            "provider": "openrouter", "model": "anthropic/claude-haiku-4-5",
            "rust_path": "/v1/messages",
        },
    }
    routes.update(aliases)
    claims = urlsafe_b64encode(b'{"https://api.openai.com/auth":{"chatgpt_account_id":"acct-q05"}}').decode().rstrip("=")
    rows = []

    def add(route_id, name, *, schema="ordinary", strict=None, policy="allow", action="success",
            invoke=True, args=None, expected=None, model=None, compat=None, reject_strict=None,
            install="normal", also=None, direct=None):
        route = deepcopy(routes[route_id])
        if model:
            route["path"] = route["path"].replace(route["model"], model)
            route["model"] = model
        route["key"] = f"fixture.{claims}.fixture" if route["auth"] == "codex" else "schema-fixture-key"
        input_schema = fixture["schemas"][schema] if isinstance(schema, str) else schema
        definition = {"name": "lookup", "description": "Fixture lookup", "input_schema": input_schema}
        if strict:
            definition["constrained_sampling"] = {"type": "json_schema", "strict": strict}
        row = {"id": route_id + "/" + name, "route": route, "definition": definition, "policy": policy,
               "action": action, "install": install, "reject_strict": reject_strict,
               "expected": expected or ("execute" if invoke and policy == "allow" else policy if invoke else "text")}
        if direct:
            row["direct"] = direct
        if invoke:
            row["args"] = fixture["args"] if args is None else args
            row["converted"] = fixture["converted"] if args is None else args
        if compat is not None:
            row["compat_strict"] = compat
        if also is not None:
            row["also"] = [definition | {"description": "Second fixture"} | also]
        rows.append(row)

    for route_id, route in routes.items():
        add(route_id, "allow")
        add(route_id, "deny", policy="deny")
        add(route_id, "invalid", args=fixture["args"] | {"value": "unconvertible-sample"}, expected="invalid")
        if route_id in aliases:
            continue
        if route_id == PI_MESSAGES:
            add(route_id, "strict-relay", strict="require", invoke=False)
            continue
        strict_args = {"model": "gemini-3-flash-preview"} if route_id in GOOGLE else {"compat": True}
        add(route_id, "strict-require", strict="require", **strict_args)
        add(route_id, "strict-bare-const-prefer", schema="bare-const", strict="prefer", invoke=False, **strict_args)
        add(route_id, "strict-bare-const-require", schema="bare-const", strict="require",
            invoke=False, expected="provider-reject", **strict_args)
        add(route_id, "strict-disabled", strict="require", invoke=False, expected="provider-reject", compat=False)
        if route["family"] in {"chat", "responses", "google"}:
            add(route_id, "multiline", action="multiline")
            add(route_id, "blank", action="blank")
        if route["family"] == "responses":
            add(route_id, "image-result", action="image")
    for route_id in (ANTHROPIC, BEDROCK):
        add(route_id, "remote-prefer-fallback", strict="prefer", compat=True, reject_strict="limit")
        add(route_id, "remote-require-failure", strict="require", compat=True, reject_strict="limit",
            invoke=False, expected="remote-reject")
        add(route_id, "remote-prefer-unrelated-failure", strict="prefer", compat=True, reject_strict="unrelated",
            invoke=False, expected="remote-reject")
    add(BEDROCK, "native-tool-choice-none", strict="require", invoke=False, direct="none")
    for route_id in sorted(GOOGLE):
        add(route_id, "constants", schema="constants", invoke=False)
        add(route_id, "explicit-strict-enable", strict="require", compat=True, invoke=False)
        add(route_id, "explicit-strict-disable", model="gemini-3-flash-preview", strict="require",
            compat=False, invoke=False, expected="provider-reject")
        add(route_id, "prefixed-version", model="fixture-gemini-4-example", strict="require", invoke=False)
    add(ANTHROPIC, "root-combinators", schema="root-combinators", args={"text": "ok"})
    add(ANTHROPIC, "existing-minimum", invoke=False, strict="prefer", compat=True,
        schema={"type": "object", "properties": {"n": {"type": "integer", "minimum": 1}}})
    for shape, required in (("null", None), ("string", "path"), ("number", 1), ("boolean", False),
                            ("object", {"path": True}), ("member-type", [1]), ("unknown-name", ["unknown"])):
        for with_property in (False, True):
            schema = {"type": "object", "required": required}
            if with_property:
                schema["properties"] = {"path": {"type": "string"}}
            add(ANTHROPIC, f"existing-required-{shape}-{int(with_property)}", schema=schema,
                invoke=False, strict="prefer", compat=True)
    add(CHAT, "strict-untyped", schema="untyped", strict="require", compat=True,
        invoke=False, expected="provider-reject")
    add(CHAT, "strict-bare-enum", schema="bare-enum", strict="require", compat=True, invoke=False)
    add(CHAT, "strict-numeric-key-order", schema="numeric-keys", strict="require", compat=True, invoke=False)
    add(CHAT, "outside-strict", strict="prefer", compat=False)
    add(CHAT, "invalid-regex", schema="invalid-regex", args={"value": "sample"}, expected="registration-schema")
    add(CHAT, "legacy-recursive", schema="legacy-recursive", args={}, expected="registration-schema")
    add(CHAT, "missing-ref", schema="missing-ref", args={"value": "sample"}, expected="invalid")
    add(CHAT, "replace", install="replace", also={"name": "secondary"})
    add(CHAT, "duplicate", install="duplicate", also={}, expected="duplicate")
    add(CHAT, "reject-replacement", install="reject-replacement")
    add(CHAT, "observation-veto", policy="veto")
    add(CHAT, "ordinary-execution-error", action="throw")
    add(RESPONSES, "returned-error", action="error-result")
    return rows


def cases_by_id():
    rows = plan()
    by_id = {row["id"]: row for row in rows}
    require(len(by_id), len(rows), "unique tool schema IDs")
    return by_id


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, epilog="Run %(prog)s --list-cases alone to list case IDs and SDK or Agent entry points."
    )
    if "--list-cases" in sys.argv[1:]:
        if len(sys.argv) != 2:
            parser.error("use --list-cases alone")
        for name, row in cases_by_id().items():
            print(name, "SDK" if row.get("direct") else "Agent", sep="\t")
        return

    parser.add_argument("--repeat", type=int, default=3)
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--select", default="", help="legacy substring filter")
    selection.add_argument("--case", action="append", help="exact route/scenario ID, repeat for more")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--verify", action="store_true", help="verify instead of only capturing release observations")
    mode.add_argument("--observe-only", action="store_true", help="capture without a verdict")
    args = agent_arguments(parser)
    args.verify = args.verify or bool(args.source_build and not args.observe_only)
    if args.repeat < 1:
        parser.error("repeat must be positive")
    if args.source_build and args.verify and args.repeat < 3:
        parser.error("source verification requires at least three rounds")
    selected = [row for key, row in selected_cases(cases_by_id(), args.case).items() if args.select in key]
    if not selected:
        parser.error("no matching cases")
    output = args.output.resolve()
    install, baseline = agent_target(args, PUBLISHED_SOURCES, ())
    if args.snapshot:
        baseline["verified_install_lock"] = baseline["published_lock_sha256"]
    output.mkdir(parents=True, exist_ok=False)
    cases = output / "cases.json"
    write_json(cases, selected)
    build = build_probe(
        args.cargo_log.resolve(strict=True), output, release=True,
        source=TOOLS / "agent/observe_agent_tool_schema.rs", stem="observe-agent-tool-schema",
        externs=frozenset({"futures_util", "opi_agent", "opi_ai", "serde", "serde_json", "tokio", "tokio_util"}),
    )
    write_json(output / "build.json", build)
    command = ["node", "--experimental-import-meta-resolve", str(TOOLS / "agent/observe_agent_tool_schema.mjs"),
               str(install), build["exe"], str(cases), baseline["version"]]
    comparisons = []
    stdout_digests = []
    for index in range(1, args.repeat + 1):
        try:
            run = run_json(command, REPO_ROOT, timeout=180)
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
            (output / f"round-{index}.stderr").write_bytes(error.stderr or b"")
            (output / f"round-{index}.stdout").write_bytes(error.stdout or b"")
            raise
        write_json(output / f"round-{index}.json", run["trace"])
        (output / f"round-{index}.stderr").write_text(run["stderr"], encoding="utf-8")
        stdout_digests.append(run["stdout_sha256"])
        if args.observe_only:
            require([row["id"] for row in run["trace"]], [row["id"] for row in selected], "observed scenarios")
            print(f"round {index}: {len(selected)} paired scenarios captured", flush=True)
            continue
        comparison = compare(selected, run["trace"])
        comparisons.append(comparison)
        write_json(output / f"comparison-{index}.json", comparison)
        if index == 1 and args.verify and not comparison["defects"]:
            write_json(output / "comparator-negative.json", verify_mutations(selected, run["trace"]))
        print(f"round {index}: {len(run['trace'])} paired scenarios, "
              f"{len(comparison['defects'])} failed checks", flush=True)
    check_agent_target(install, baseline)
    require(file_hash(Path(build["exe"])), build["sha256"], "unchanged release consumer")
    write_json(output / "inputs.json", {"baseline": baseline, "command": command,
               "mode": "verify" if args.verify else "observe-only",
               "cases": [row["id"] for row in selected], "stdout_sha256": stdout_digests,
               "files": {str(path.relative_to(REPO_ROOT)): file_hash(path) for path in (
                   FIXTURE, ROUTES, TOOLS / "pi_runtime.mjs", TOOLS / "agent/observe_agent_tool_schema.mjs", TOOLS / "agent/observe_agent_tool_schema.rs",
                   TOOLS / "wire_q05_frames.mjs", Path(__file__).with_name("compare_agent_tool_schema.py"),
                   Path(__file__), REPO_ROOT / "crates/opi-ai/tests/wire_q05/route.rs",
               )}})
    if args.verify and (any(row["defects"] for row in comparisons) or
                        any(row != comparisons[0] for row in comparisons[1:])):
        raise SystemExit("comparison failed or repeated evidence changed")


if __name__ == "__main__":
    main()
