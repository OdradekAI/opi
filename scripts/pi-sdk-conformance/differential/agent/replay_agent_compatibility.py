"""Pair Pi compatibility calls with the corresponding Rust SDK and Agent entries."""
import json
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from agent.replay_agent_strict_cleanup import MODELS, arguments, replay, write
from agent.compare_agent_compatibility import compare, controls


SDK_ENTRIES = ("simple", "complete-simple", "native", "complete-native", "direct", "complete-direct")
ALTERNATES = {"anthropic": "claude-opus-4-6", "bedrock": "global.openai.gpt-6.1-sol"}


def fixture():
    cases = {}

    def group(name):
        steps = cases[name] = []

        def call(route, entry, session, replies=("ok",), *, strict=(True,), terminal="stop",
                 effect=None, downgrade=False, options=None, model=None, omit_max=False, retries=1):
            steps.append({
                "id": f"{name}-{len(steps)}", "route": route, "entry": "agent" if entry == "agent" else "sdk",
                "compat": entry, "session": session, "replies": replies, "strict": strict,
                "terminal": terminal, "effect": effect, "collection": len(steps) % 2,
                "requireOnly": False, "retries": retries, "smithy": "standard", "hostAttempts": 2,
                "extraPrefer": 0, "optionalFields": 0, "diagnostics": downgrade,
                "options": options, "model": model, "omitMax": omit_max,
            })

        def cleanup(session):
            steps.append({"id": f"{name}-{len(steps)}", "session": session, "collection": len(steps) % 2})

        return call, cleanup

    for route, sibling in (("anthropic", "bedrock"), ("bedrock", "anthropic")):
        call, _ = group(f"{route}-selection")
        for entry in (*SDK_ENTRIES, "agent"):
            native = entry not in ("simple", "complete-simple", "agent")
            call(route, entry, None, options="native" if native else "neutral" if entry != "agent" else None,
                 model=ALTERNATES[route] if native or entry == "agent" else None)

        call, cleanup = group(f"{route}-memory")
        call(route, "native", "Tenant/A", ("grammar", "ok"), strict=(True, False), downgrade=True)
        call(route, "complete-direct", "Tenant/a", ("union", "ok"), strict=(True, False), downgrade=True)
        call(sibling, "agent", "Tenant/A", strict=(False,))
        call(route, "complete-simple", "Tenant/a", strict=(False,))
        cleanup("Tenant")
        call(sibling, "simple", "Tenant/A", strict=(False,))
        cleanup("Tenant/A")
        call(sibling, "agent", "Tenant/A")
        call(route, "direct", "Tenant/a", strict=(False,))
        cleanup(None)
        call(route, "complete-native", "Tenant/a")
        call(sibling, "complete-direct", "Tenant/A")

        call, _ = group(f"{route}-failures")
        for entry in SDK_ENTRIES[:4]:
            call(route, entry, None, (), strict=(), terminal="error", effect="missing-api")
        if route == "anthropic":
            call(route, "simple", None, ("ok",), terminal="error", effect="missing-provider")
        call(route, "complete-direct", None, (), strict=(), terminal="aborted", effect="pre-cancel")
        call(route, "complete-native", "response-hook", ("grammar",), terminal="error", effect="reject-response")
        call(sibling, "simple", "response-hook")
        call(route, "direct", "repeated", ("count", "grammar"), strict=(True, False), terminal="error", downgrade=True)

        call, cleanup = group(f"{route}-cancel")
        for entry in ("simple", "native", "direct", "agent"):
            call(route, entry, f"held/{entry}", ("hold",), terminal="aborted", effect="abort-body")
        call(route, "complete-simple", "callback", ("grammar",), terminal="aborted", effect="abort-rejection")
        call(sibling, "native", "callback")
        cleanup(None)
        call(sibling, "agent", "held/agent")

    call, _ = group("bedrock-retry")
    for entry in (*SDK_ENTRIES, "agent"):
        call("bedrock", entry, None, ("throttle", "grammar", "throttle", "ok"),
             strict=(True, True, False, False), downgrade=True)

    call, cleanup = group("bedrock-backoff-cancel")
    for entry in (*SDK_ENTRIES, "agent"):
        call("bedrock", entry, f"backoff/{entry}", ("grammar", "throttle", "unexpected"),
             strict=(True, False), terminal="aborted", effect="abort-backoff", downgrade=True)
    call("anthropic", "native", "backoff/direct", strict=(False,))
    cleanup("backoff/direct")
    call("bedrock", "complete-direct", "backoff/direct")
    call("bedrock", "agent", "backoff/simple", strict=(False,))
    cleanup(None)
    call("bedrock", "agent", "backoff/simple")

    call, _ = group("bedrock-native-default")
    for model in ("global.anthropic.claude-sonnet-4-6", ALTERNATES["bedrock"]):
        for entry in ("complete-native", "direct"):
            call("bedrock", entry, None, model=model, omit_max=True)

    call, _ = group("anthropic-retry")
    call("anthropic", "agent", None, ("throttle", "count", "transient", "ok"),
         strict=(True, True, False, False), downgrade=True)
    call("anthropic", "complete-native", None, ("transient", "ok"),
         strict=(True, True), effect="native-retry-budget")
    return {"cases": cases, "models": MODELS, "maxTokens": 37, "prompt": "check strict tools"}


def main():
    args = arguments(__doc__, agent=True)
    spec = fixture()
    output = replay(args, spec, modules_extra=("compat", "legacy-api-aliases", "api/lazy",
        "api/anthropic-messages.lazy", "api/bedrock-converse-stream.lazy", "utils/transcript"),
        sources_extra=(Path(__file__).resolve(), Path(__file__).with_name("compare_agent_compatibility.py")))
    if args.observe_only:
        return 0
    reference = None
    for index in range(1, args.rounds + 1):
        trace = output / f"round-{index}.json"
        observation = json.loads(trace.read_bytes())
        report = compare(observation, spec)
        write(trace.with_suffix(".comparison.json"), report)
        if report["mismatches"]:
            for row in report["mismatches"][:25]:
                print(json.dumps(row, ensure_ascii=False))
            return 1
        if reference is not None and report != reference:
            raise ValueError(f"{trace.name}: normalized observations changed")
        reference = report
        print(f"{trace.name}: {report['assertions']} assertions; {report['counts']}")
    mutations = controls(observation, spec)
    write(output / "comparison.json", {**reference, "controls": mutations, "rounds": args.rounds})
    print(f"{len(mutations)} deliberate mutations rejected")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
