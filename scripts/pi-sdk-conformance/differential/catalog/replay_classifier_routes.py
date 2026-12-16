#!/usr/bin/env python3
"""Replay built-in classifier routes through the released Pi and Rust product sessions."""

import argparse
import json
import platform
import subprocess
from dataclasses import dataclass
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import REPO_ROOT, file_hash, runtime_environment
from catalog.replay_product_classifiers import serve
from auth.replay_radius_profile import row
from catalog.replay_remote_catalog import product_library
from sdk.replay_schema_corpus import build_probe, read, write
from lifecycle.replay_telemetry import verify_baseline


ROOT = Path(__file__).resolve().parents[1]
JS = ROOT / "tools/catalog/observe_classifier_routes.mjs"
RUST = ROOT / "tools/catalog/observe_classifier_routes.rs"
SYSTEM, DECISIONS, WORKERS, RADIUS = ("typesafe-system-one", "openai-decisions",
                                     "cloudflare-workers-ai-system-one", "pi-decision")
API_NAMES = (SYSTEM, DECISIONS, WORKERS, RADIUS)
SOURCES = (
    "packages/coding-agent/src/core/model-runtime.ts", "packages/coding-agent/src/core/model-registry.ts",
    "packages/coding-agent/src/core/agent-session-services.ts",
    *[f"packages/ai/src/api/{api}{suffix}.ts" for api in API_NAMES for suffix in ("", ".lazy")],
    "packages/ai/src/providers/cloudflare-stream.ts", "packages/ai/src/providers/typesafe.ts",
    "packages/ai/src/providers/openrouter.ts", "packages/ai/src/providers/opencode.ts",
    "packages/ai/src/providers/vercel-ai-gateway.ts", "packages/ai/src/providers/openai.ts",
    "packages/ai/src/providers/cloudflare-workers-ai.ts", "packages/ai/src/providers/radius.ts",
)
ROUTES = {
    "typesafe": (SYSTEM, "jev-latest", "/typesafe/v1", True),
    "typesafe-env-only": (SYSTEM, "jev-latest", "/typesafe/v1", True),
    "openrouter": (SYSTEM, "typesafe/jev-1.14", "/openrouter/v1", True),
    "opencode": (SYSTEM, "jev-1.13", "/opencode/v1", False),
    "vercel-ai-gateway": (SYSTEM, "baseten/bison-1", "/vercel/v1", False),
    "openai": (DECISIONS, "gpt-6-luna", "/openai/v1", True),
    "cloudflare-clef": (WORKERS, "@cf/cloudflare/clef", "/cloudflare/fixture-account/ai", True),
    "cloudflare-jev": (WORKERS, "typesafe/jev", "/cloudflare/fixture-account/ai", True),
    "radius": (RADIUS, "cached-classifier", "/radius/v1", False),
}
CATALOGS = ("typesafe", "openrouter", "opencode", "vercel-ai-gateway", "openai", "cloudflare-workers-ai")
DIST = (
    *(("ai", f"api/{api}{suffix}.js") for api in API_NAMES for suffix in ("", ".lazy")),
    *(("ai", f"providers/data/{provider}.json") for provider in CATALOGS),
)
SUFFIX = {SYSTEM: "/systemone", DECISIONS: "/decisions", WORKERS: "/run", RADIUS: "/decision"}
ACTIVE = "openai:gpt-4.1"
KEY_A, KEY_B = "local-classifier-key-a", "local-classifier-key-b"


def fixture(name, available):
    api, model, base, images = ROUTES[name]
    provider = "cloudflare-workers-ai" if api == WORKERS else "typesafe" if name == "typesafe-env-only" else name
    steps = []

    def step(label, *, action="call", statuses=(), stop="stop", id_=model, mode="", key=KEY_A, **options):
        steps.append({"name": label, "action": action, "model": id_, "mode": mode, "key": key,
                      "statuses": list(statuses), "stop": stop, **options})

    env_only = name == "typesafe-env-only"
    if env_only:
        step("configured-offline", action="list", ready=True)
    else:
        step("offline-unconfigured", action="list", ready=False)
        step("missing-credential", stop="error", cause="missing")
        step("configured-offline", action="list", set=KEY_A, ready=True)
    step("selection", stop="selection", id_="no-such-classifier")
    step("first", statuses=(200,))
    step("retry", statuses=(503, 200))
    step("malformed", statuses=(200,), mode="malformed", stop="error", cause="provider")
    step("failure", statuses=(400,), stop="error", cause="provider")
    step("cancel", statuses=(200,), mode="hold", stop="aborted", cause="cancelled")
    step("reopened", statuses=(200,), mode="reopen")
    if not env_only:
        step("new-key", statuses=(200,), set=KEY_B, key=KEY_B)
    return {"provider": provider, "api": api, "base": base, "imageFormat": name, "images": images,
            "active": ACTIVE, "steps": steps, "available": available, "envOnly": env_only}


@dataclass
class Reply:
    fixture: dict
    step: dict
    attempt: int
    status: int

    @property
    def path(self):
        return self.fixture["base"] + SUFFIX[self.fixture["api"]]

    @property
    def label(self):
        return f"{self.step['name']}-{self.attempt}"

    def body(self):
        name, api = self.step["name"], self.fixture["api"]
        if self.status >= 400:
            return {"error": {"message": "private-classifier-fixture"}}
        invalid = name == "malformed"
        wire_id = f"{self.label}-id"
        if api == DECISIONS:
            return {"id": wire_id, "answers": [] if invalid else [
                {"name": "approved", "type": "predicate", "probability": .8},
            ]}
        if api == RADIUS:
            return {"responseId": wire_id, "answers": {} if invalid else {
                "approved": {"type": "bool", "probability": .8},
            }}
        result = {"id": wire_id, "answers": {} if invalid else {"approved": {"type": "noul", "noul": .8}}}
        if api == WORKERS:
            if self.fixture["imageFormat"] == "cloudflare-jev":
                result = {"state": "Completed", "result": result}
            return {"success": True, "result": result}
        return result


def seed(directory, scenario, origin):
    for name in ("home", "workspace", "pi", "opi"):
        (directory / name).mkdir(parents=True)
    owner, base = scenario["provider"], origin + scenario["base"]
    if scenario["api"] == WORKERS:
        base = base.replace("fixture-account", "{CLOUDFLARE_ACCOUNT_ID}")
    write(directory / "fixture.json", scenario | {"origin": origin})
    write(directory / "pi/auth.json", {})
    overlay = {"baseUrl": base}
    if owner == "radius":
        overlay["oauth"] = "radius"
        write(directory / "pi/models-store.json", {"radius": {"checkedAt": 2, "models": [
            {**row("cached-classifier"), "api": "pi-decision", "type": "classifier",
             "provider": "radius", "baseUrl": base},
        ]}})
    write(directory / "pi/models.json", {"providers": {owner: overlay}})
    sections = {"openai": "openai", "openrouter": "openrouter"}
    if owner != "radius":
        section = sections.get(owner, f'openai_compatible."{owner}"')
        (directory / "opi/config.toml").write_text(f"[providers.{section}]\nbase_url = {json.dumps(base)}\n",
                                                   encoding="utf-8")


def observe(directory, scenario, command):
    replies = [Reply(scenario, step | {"mode": "cancel-body" if step["mode"] == "hold" else ""},
                     index, status) for step in scenario["steps"]
               for index, status in enumerate(step["statuses"], 1)]
    directory.mkdir(parents=True)
    with serve(directory, replies, None) as (origin, requests, release, errors, pending):
        seed(directory, scenario, origin)
        command = [*command, str(directory)]
        env = runtime_environment() | {"HOME": str(directory / "home"), "USERPROFILE": str(directory / "home"),
                                       "CLOUDFLARE_ACCOUNT_ID": "fixture-account"}
        if scenario["envOnly"]:
            env["TYPESAFE_API_KEY"] = KEY_A
        completed = subprocess.run(command, env=env, cwd=directory / "workspace", capture_output=True, timeout=60)
        (directory / "stdout.json").write_bytes(completed.stdout)
        (directory / "stderr.log").write_bytes(completed.stderr)
        if completed.returncode:
            raise ValueError(f"{command[0]} observer exit {completed.returncode}: {directory / 'stderr.log'}")
    return {"results": json.loads(completed.stdout), "requests": requests, "release": release,
            "errors": errors, "missingWire": [reply.label for reply in pending]}


def compare(name, scenario, traces):
    failures = []
    checks = 0

    def check(actual, expected, label):
        nonlocal checks
        checks += 1
        if actual != expected:
            failures.append({"path": f"{name}/{label}", "actual": actual, "expected": expected})

    api, owner = scenario["api"], scenario["provider"]
    for runtime, trace in traces.items():
        check(trace["errors"], [], f"{runtime}/unexpected peer traffic")
        check(trace["missingWire"], [], f"{runtime}/missing requests")
        check(trace["release"], [["cancel", "disconnected"]], f"{runtime}/released held body")
        check([row["name"] for row in trace["results"]], [row["name"] for row in scenario["steps"]],
              f"{runtime}/step order")
        rows = {row["name"]: row["output"] for row in trace["results"]}
        for step in scenario["steps"]:
            label = f"{runtime}/{step['name']}"
            output = rows[step["name"]]
            if step["action"] == "list":
                check(output["known"], [api, step["model"]], f"{label}/offline lookup")
                check(output["available"], scenario["available"] if step["ready"] else [],
                      f"{label}/offline visibility")
                continue
            stop, statuses = step["stop"], step["statuses"]
            expected_events = [["selection"]] if stop == "selection" else (
                ([["payload"]] + [["response", status] for status in statuses] if statuses else [])
                + [["result", stop]])
            check(output["events"], expected_events, f"{label}/event order and terminal")
            if stop == "selection" or "result" not in output:
                continue
            result = output["result"]
            check([result["api"], result["provider"], result["model"]],
                  [api, owner, step["model"]], f"{label}/dispatched identity")
            check(result["probability"], .8 if stop == "stop" else None, f"{label}/answer")
            id_expected = (statuses and api != DECISIONS and
                           (stop == "stop" or step["mode"] == "malformed"))
            check(result["id"], f"{step['name']}-{len(statuses)}-id" if id_expected else None,
                  f"{label}/provider response ID")
            check(bool(result["error"]), stop != "stop", f"{label}/diagnostic")
            if runtime == "rust":
                check(result["cause"], step.get("cause"), f"{label}/typed cause")
                check("private-classifier-fixture" in (result["error"] or ""), False, f"{label}/redaction")
            for request in trace["requests"]:
                if request["headers"].get("x-fixture-step") != step["name"]:
                    continue
                check(request["headers"].get("authorization"), f"Bearer {step['key']}", f"{label}/credential")
                check(request["headers"].get("content-type"), "application/json", f"{label}/content type")
                body = request["body"]
                check(body.get("fixture_hook"), "applied", f"{label}/transformed body")
                check(body.get("model"), step["model"], f"{label}/wire model")
        retries = [request["body"] for request in trace["requests"]
                   if request["headers"].get("x-fixture-step") == "retry"]
        check(len(retries), 2, f"{runtime}/retry count")
        if len(retries) == 2:
            check(retries[0], retries[1], f"{runtime}/retry retains transformed body")

    def wire(trace):
        return [
            [request["path"], request["status"], request["body"],
             *(request["headers"].get(key) for key in
               ("x-fixture-step", "authorization", "content-type", "typesafe-danger-zone-images"))]
            for request in trace["requests"]
        ]
    if traces.keys() == {"pi", "rust"}:
        check(wire(traces["pi"]), wire(traces["rust"]), "paired actual requests")
    return {"checks": checks, "failures": failures}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("snapshot", type=Path)
    parser.add_argument("product_install", type=Path)
    parser.add_argument("product_archive", type=Path)
    parser.add_argument("cargo_log", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--diagnostic", action="store_true")
    parser.add_argument("--case", action="append", choices=tuple(ROUTES))
    args = parser.parse_args()
    if args.rounds < (1 if args.diagnostic else 3) or (args.case and not args.diagnostic):
        parser.error("formal replay requires at least three rounds and the full scenario matrix")
    snapshot, install, archive = (path.resolve(strict=True) for path in
                                   (args.snapshot, args.product_install, args.product_archive))
    baseline = verify_baseline(snapshot, SOURCES, DIST)
    product, count = product_library(archive, install, snapshot)
    for package, dist in DIST:
        if file_hash(install / f"node_modules/@earendil-works/pi-{package}/dist" / dist) != (
            baseline["dist"][f"packages/{package}/dist/{dist}"]
        ):
            raise ValueError(f"published product dependency differs: {dist}")
    availability = {provider: sorted(
        row["id"] for family in read(install / "node_modules/@earendil-works/pi-ai/dist/providers/data"
                                    / f"{provider}.json").values() for row in family.values()
        if row.get("type") == "classifier"
    ) for provider in CATALOGS}
    availability["radius"] = ["cached-classifier"]
    output = args.output.resolve()
    output.mkdir()
    candidate = build_probe(args.cargo_log, output, source=RUST, release=True, stem="observe-classifier-routes",
                            cargo_native_links=True,
                            externs=frozenset({"opi_ai", "opi_coding_agent", "serde_json", "tokio", "tokio_util"}))
    rounds = []
    for index in range(1, args.rounds + 1):
        rows = {}
        for name in args.case or ROUTES:
            provider = ("cloudflare-workers-ai" if name.startswith("cloudflare-")
                        else "typesafe" if name == "typesafe-env-only" else name)
            scenario = fixture(name, availability[provider])
            traces = {}
            for runtime, command in (("pi", ["node", str(JS), str(product)]), ("rust", [candidate["exe"]])):
                traces[runtime] = observe(output / str(index) / name / runtime, scenario, command)
            result = compare(name, scenario, traces)
            rows[name] = {"traces": traces, **result}
            print(f"{index} {name}: {result['checks']} checks, {len(result['failures'])} mismatches", flush=True)
        trace = output / f"round-{index}.json"
        write(trace, rows)
        rounds.append({"trace": trace.name, "sha256": file_hash(trace),
                       "checks": sum(row["checks"] for row in rows.values()),
                       "failures": [failure for row in rows.values() for failure in row["failures"]]})
    if file_hash(Path(candidate["exe"])) != candidate["sha256"]:
        raise ValueError("Rust product consumer changed during replay")
    write(output / "report.json", {"baseline": baseline, "productArchive": file_hash(archive),
          "publishedProductModules": count, "candidate": candidate, "platform": platform.platform(),
          "rounds": rounds, "sources": {str(path): file_hash(path) for path in (JS, RUST, Path(__file__))}})
    return int(any(run["failures"] for run in rounds))


if __name__ == "__main__":
    raise SystemExit(main())
