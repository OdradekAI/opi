"""Pair Agent and Models strict-tool acquisition against the selected Pi target."""
import argparse
import json
from pathlib import Path
import platform
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, REPO_ROOT, file_hash, require, runtime_environment
from pi_source import agent_arguments, agent_target, check_agent_target, selected_cases
from rust_probe import build_probe


TOOLS = DIFFERENTIAL_PATH / "tools"
PI = TOOLS / "agent/observe_agent_strict_cleanup.mjs"
RUST = PI.with_suffix(".rs")
TLS = REPO_ROOT / "crates/opi-ai/tests/fixtures/adc-external"
EXTERNS = frozenset({"opi_ai", "opi_agent", "serde_json", "futures_util", "tokio", "tokio_util"})
MODELS = {"anthropic": "claude-sonnet-4-6", "bedrock": "global.openai.gpt-6.1-terra"}


def fixture():
    cases = {}

    def scenario(name):
        steps = cases[name] = []

        def call(route, entry, session, replies=("ok",), *, strict=(True,), payload=None,
                 terminal="stop", effect=None, collection=0, require_only=False, retries=1,
                 smithy="standard", diagnostics=False, host_attempts=2, extra_prefer=0, optional_fields=0):
            steps.append({
                "id": f"{name}-{len(steps)}", "route": route, "entry": entry, "session": session,
                "replies": replies, "strict": strict, "payload": strict if payload is None else payload,
                "effect": effect, "terminal": terminal, "collection": collection,
                "requireOnly": require_only, "retries": retries, "smithy": smithy,
                "diagnostics": diagnostics, "hostAttempts": host_attempts,
                "extraPrefer": extra_prefer, "optionalFields": optional_fields,
            })

        def cleanup(session, collection=1):
            steps.append({"id": f"{name}-{len(steps)}", "session": session, "collection": collection})

        return call, cleanup

    call, _ = scenario("anthropic-agent-retry")
    call("anthropic", "agent", "one", ("throttle", "grammar", "transient", "ok"),
         strict=(True, True, False, False), payload=(True, False), diagnostics=True)
    call("bedrock", "sdk", "one", strict=(False,))
    call("anthropic", "sdk", "one", strict=(False,))
    call("bedrock", "agent", "other")

    call, _ = scenario("bedrock-agent-retry")
    call("bedrock", "agent", "one", ("throttle", "count", "throttle", "ok"),
         strict=(True, True, False, False), payload=(True, False), diagnostics=True)
    call("anthropic", "sdk", "one", strict=(False,), collection=1)
    call("bedrock", "sdk", "one", strict=(False,))
    call("anthropic", "agent", "other")
    call("bedrock", "agent", "host-cap", ("throttle", "throttle", "unexpected"),
         strict=(True, True), payload=(True,), retries=3, terminal="error")

    call, cleanup = scenario("named-and-global")
    call("anthropic", "sdk", "tenant/A", ("union", "ok"), strict=(True, False), diagnostics=True)
    call("bedrock", "sdk", "tenant/a", ("grammar", "ok"), strict=(True, False), diagnostics=True)
    cleanup("tenant")
    call("bedrock", "agent", "tenant/A", strict=(False,), collection=1)
    call("anthropic", "agent", "tenant/a", strict=(False,))
    cleanup("tenant/A")
    call("anthropic", "agent", "tenant/A")
    call("bedrock", "agent", "tenant/a", strict=(False,), collection=1)
    cleanup(None)
    call("bedrock", "sdk", "tenant/a")
    call("anthropic", "sdk", "tenant/A", collection=1)

    call, cleanup = scenario("missing-and-empty")
    call("bedrock", "agent", None, ("grammar", "ok"), strict=(True, False), diagnostics=True)
    call("anthropic", "sdk", None)
    call("anthropic", "agent", "", ("count", "ok"), strict=(True, False), diagnostics=True)
    call("bedrock", "sdk", "", strict=(False,))
    call("anthropic", "sdk", "named", ("union", "ok"), strict=(True, False), diagnostics=True)
    cleanup("")
    call("bedrock", "agent", "")
    call("anthropic", "agent", "named")
    cleanup(None)
    call("bedrock", "sdk", "")
    call("anthropic", "sdk", "named")

    for route, sibling in (("anthropic", "bedrock"), ("bedrock", "anthropic")):
        call, cleanup = scenario(f"{route}-failed-limits")
        call(route, "agent", "require", ("count",), strict=(None,), terminal="error", require_only=True)
        call(sibling, "sdk", "require")
        call(route, "sdk", "wrong-name", ("wrong",), terminal="error")
        call(sibling, "agent", "wrong-name")
        call(route, "agent", "wrong-case", ("different-case",), terminal="error")
        call(sibling, "sdk", "wrong-case")
        call(route, "agent", "repeated", ("grammar", "count"), strict=(True, False),
             terminal="error", diagnostics=True)
        call(sibling, "sdk", "repeated", strict=(False,))
        cleanup("repeated")
        call(route, "agent", "repeated")
        call(route, "sdk", "handoff", ("stream-error",), terminal="error")
        call(sibling, "agent", "handoff")

        call, cleanup = scenario(f"{route}-cancel")
        for entry, next_entry in (("sdk", "agent"), ("agent", "sdk")):
            session = f"after-rejection-{entry}"
            call(route, entry, session, ("grammar",), terminal="aborted", effect="abort-rejection")
            call(sibling, next_entry, session)
            session = f"during-body-{entry}"
            call(route, entry, session, ("hold",), terminal="aborted", effect="abort-body")
            call(sibling, next_entry, session)
        call(route, "agent", "after-learning", ("union",), payload=(True, False), terminal="aborted",
             effect="abort-variant", diagnostics=True)
        call(sibling, "sdk", "after-learning", strict=(False,))
        cleanup("after-learning")
        call(route, "agent", "after-learning")
        call(route, "sdk", "clean-during-rejection", ("grammar", "ok"), strict=(True, False),
             effect="cleanup-rejection", diagnostics=True)
        call(sibling, "agent", "clean-during-rejection", strict=(False,))
        cleanup(None)
        call(sibling, "sdk", "clean-during-rejection")

    call, _ = scenario("bedrock-modeled-status")
    for entry in ("agent", "sdk"):
        call("bedrock", entry, f"422-{entry}", ("validation-422", "ok"),
             strict=(True, False), diagnostics=True)
        call("anthropic", "sdk", f"422-{entry}", strict=(False,))
    call("anthropic", "sdk", "422-counterpart", ("validation-422",), terminal="error")
    call("bedrock", "agent", "422-counterpart")
    call("bedrock", "agent", "conflict", ("conflict", "unexpected"), terminal="error")
    call("bedrock", "sdk", "auth", ("validation-403", "wrong"), terminal="error")
    call("anthropic", "agent", "auth")

    call, cleanup = scenario("bedrock-adaptive-cancel")
    # Cancel at payload rebuild. The native Bedrock replay controls the
    # adaptive clock to cancel inside the token wait and after admission.
    call("bedrock", "agent", "adaptive", ("throttle", "grammar"), strict=(True, True),
         payload=(True, False), terminal="aborted", effect="abort-variant",
         smithy="adaptive", diagnostics=True)
    call("anthropic", "sdk", "adaptive", strict=(False,))
    cleanup(None)
    call("bedrock", "agent", "adaptive", smithy="adaptive")

    call, _ = scenario("explicit-zero-retry")
    call("bedrock", "agent", "zero", ("throttle", "unexpected"), retries=0, terminal="error")
    call("bedrock", "agent", "zero", ("grammar", "ok"), retries=0,
         strict=(True, False), diagnostics=True)
    call("anthropic", "sdk", "zero", strict=(False,))

    call, cleanup = scenario("tool-and-union-boundaries")
    for route in MODELS:
        call(route, "agent", f"{route}/20-tools", extra_prefer=18)
        call(route, "sdk", f"{route}/21-tools", ("count", "ok"), extra_prefer=19,
             strict=(True, False), diagnostics=True)
        call(route, "sdk", f"{route}/16-unions", optional_fields=15)
        call(route, "agent", f"{route}/17-unions", ("union", "ok"), optional_fields=16,
             strict=(True, False), diagnostics=True)
        cleanup(f"{route}/21-tools")
        call(route, "agent", f"{route}/21-tools", extra_prefer=18)
    return {"cases": cases, "models": MODELS, "maxTokens": 37, "prompt": "check strict tools"}


def write(path, value):
    with path.open("x", encoding="utf-8", newline="\n") as output:
        json.dump(value, output, indent=2, ensure_ascii=False, sort_keys=True)
        output.write("\n")


def arguments(description, *, agent=False):
    parser = argparse.ArgumentParser(description=description)
    parser.add_argument("--rounds", default=3, type=int)
    parser.add_argument("--observe-only", action="store_true")
    if agent:
        parser.add_argument("--case", action="append", help="exact session group, repeat for more")
        args = agent_arguments(parser)
    else:
        parser.add_argument("snapshot", type=Path)
        parser.add_argument("cargo_log", type=Path)
        parser.add_argument("output", type=Path)
        args = parser.parse_args()
    if args.rounds < (1 if args.observe_only else 3):
        parser.error("verification needs at least three paired rounds")
    return args


def replay(args, manifest, *, modules_extra=(), sources_extra=()):
    manifest["cases"] = selected_cases(manifest["cases"], args.case)
    output = args.output.resolve()
    modules = ("index", "models", "session-resources", "api/strict-tool-limits",
               "api/anthropic-messages", "api/bedrock-converse-stream", "utils/provider-retry",
               "providers/anthropic", "providers/amazon-bedrock", *modules_extra)
    install, baseline = agent_target(args, [f"packages/ai/src/{module}.ts" for module in modules] + [
        "packages/agent/src/agent-loop.ts", "packages/agent/src/agent.ts",
        *[f"packages/ai/test/{name}.test.ts" for name in ("strict-tool-limits",
            "anthropic-strict-tool-fallback", "bedrock-strict-tool-fallback")],
    ], [("ai", f"{module}.js") for module in modules])
    output.mkdir()
    path = output / "cases.json"
    write(path, manifest)
    candidate = build_probe(args.cargo_log, output, source=RUST, release=True,
                            externs=EXTERNS, stem="observe-agent-strict-cleanup")
    command = ["node", "--experimental-import-meta-resolve", str(PI), str(install),
               candidate["exe"], str(path), str(TLS), baseline["version"]]
    proofs = []
    for index in range(1, args.rounds + 1):
        target = output / f"round-{index}.json"
        with target.open("xb") as stdout, target.with_suffix(".stderr").open("xb") as stderr:
            result = subprocess.run(command, cwd=REPO_ROOT, env=runtime_environment() | {
                "NODE_EXTRA_CA_CERTS": str(TLS / "ca.pem"),
            }, stdout=stdout, stderr=stderr, timeout=180)
        require(result.returncode, 0, f"loopback trace (see {target.with_suffix('.stderr')})")
        proofs.append({"trace": target.name, "sha256": file_hash(target)})
        print(f"round {index}: {len(manifest['cases'])} Agent/Models groups", flush=True)
    check_agent_target(install, baseline)
    require(file_hash(Path(candidate["exe"])), candidate["sha256"], "unchanged release consumer")
    sources = [PI, TOOLS / "pi_runtime.mjs", RUST, RUST.with_name("observe_agent_compatibility.rs"),
               PI.parents[1] / "wire_q05_frames.mjs", Path(__file__).resolve(), path, *sources_extra,
               Path(__file__).with_name("compare_agent_strict_cleanup.py").resolve(),
               *[TLS / name for name in ("ca.pem", "server.pem", "server.key")], REPO_ROOT / "Cargo.lock"]
    write(output / "report.json", {"baseline": baseline, "candidate": candidate, "command": command,
        "mode": "observe-only" if args.observe_only else "verify",
        "platform": platform.platform(), "rounds": proofs, "cases": list(manifest["cases"]),
        "sources": {str(source): file_hash(source) for source in sources}})
    return output


def main():
    from agent.compare_agent_strict_cleanup import verify

    args = arguments(__doc__, agent=True)
    manifest = fixture()
    output = replay(args, manifest)
    return 0 if args.observe_only else verify(output, manifest)


if __name__ == "__main__":
    raise SystemExit(main())
