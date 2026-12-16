"""Pair public transport release consumers and regrade their periodic S04/S05 checkpoints."""

from __future__ import annotations

import argparse
from contextlib import ExitStack
from copy import deepcopy
import gzip
import itertools
import json
import platform
import signal
import subprocess
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, FIXTURE_DIR, REPO_ROOT, file_hash
from performance.replay_resource_soak import Child, check_cleanup, timeout
from lifecycle.replay_telemetry import require, verify_baseline
from performance.wire_q05_compare import normalized_request


POLICY_FILE = FIXTURE_DIR / "transport-soak.json"
WIRE_FILE = FIXTURE_DIR / "wire-q05.json"
TOOLS = DIFFERENTIAL_PATH / "tools"
TEST = "observe_transport_soak"
SIDES = ("pi", "rust")
WARMUP = {"mode": "normal", "count": 1, "concurrency": 1, "replay": True, "key_prefix": "warmup/normal/1/0"}


def routes():
    wire = json.loads(WIRE_FILE.read_text(encoding="utf-8"))["routes"]
    entries = {name: route for name, route in wire.items() if name != "openai-chat-sse"}
    entries["codex-auto-fallback"] = {**entries["codex-responses-sse"], "transport": "auto"}
    entries["bedrock-http2"] = {**entries["bedrock-converse-stream"], "http2": True}
    entries["anthropic-single-feature"] = entries["anthropic-messages-sse"]
    return entries


def plan(policy, short):
    cells = list(itertools.product(policy["scenarios"], policy["concurrencies"]))
    yield "warmup", WARMUP
    for round_number in range(policy["preflight_rounds"]):
        for mode, concurrency in cells:
            yield "preflight", {
                "mode": mode, "count": concurrency, "concurrency": concurrency, "replay": True,
                "key_prefix": f"preflight/{round_number}/{mode}/{concurrency}",
            }
    if not short:
        size = policy["requests_per_checkpoint"]
        for mode, concurrency in cells:
            for offset in range(0, policy["requests_per_cell"], size):
                yield "soak", {
                    "mode": mode, "count": size, "concurrency": concurrency, "replay": False,
                    "key_prefix": f"soak/{mode}/{concurrency}/{offset}",
                }


def check_row(row, baselines, route, policy):
    mode = row["command"]["mode"]
    count = row["command"]["count"]
    chunks = policy["text_chunks"]
    preflight = row["command"]["replay"]
    abandoned = mode in ("stop", "unread") and not preflight
    cancel_at_start = mode == "cancel" and route.get("cancel_on_start", False)
    prefix = [["start"], ["text_start"], ["text_delta"]]
    error = mode in ("error", "cancel")
    expected_raw = 0 if cancel_at_start else 1 if error else chunks
    transports = {"auto": "http", "sse": "http", "websocket": "upgrade"}
    transport = route.get("transport", "sse")
    samples = {}
    bodies = {}
    for side in SIDES:
        label = f"{side} {route['api']} {mode}"
        client, peer = row[side]["client"], row[side]["peer"]
        resources = client["resources"]
        baseline = baselines.get(side)
        if route.get("http2") and side == "rust":
            require(resources["tasks"], 1, f"{label} sole fixed HTTP/2 pool task")
            check_cleanup({**resources, "tasks": 0}, baseline, side)
        else:
            check_cleanup(resources, baseline, side)
        if baseline is not None:
            require(resources["threads"], baseline["threads"], f"{label} thread baseline")
        require(resources["witnesses"]["request_callbacks"], count, f"{label} callbacks sampled")
        if side == "pi":
            require(resources["witnesses"]["stream"], count, f"{label} streams sampled")
            require(resources["witnesses"]["caller_signal"], count, f"{label} signals sampled")
            require(resources["witnesses"].get("result", 0), 0 if abandoned else count, f"{label} results sampled")
        require(client["count"], count, f"{label} client completed")
        require(client["peak"], min(count, row["command"]["concurrency"]), f"{label} maximum in flight")
        sample = samples[side] = client["sample"]
        require(sample["raw_text"], expected_raw, f"{label} raw text delivery")
        require(sample["payload"], 1, f"{label} payload callback")
        if abandoned:
            require(sample["trace"], prefix if mode == "stop" else [], f"{label} partial or unconsumed queue")
            require(sample["delivered"], "abandoned", f"{label} delivery")
        else:
            trace = sample["trace"]
            status = [] if route["family"] == "google" or transport == "websocket" else [200]
            require(sample["response"], status, f"{label} response callback")
            start = [["start"]] if cancel_at_start else prefix
            if error:
                require(trace[:len(start)], start, f"{label} failure prefix")
                require(trace[len(start):-1] in ([], [["text_end"]]), True, f"{label} text closure")
                reason = "aborted" if mode == "cancel" else "error"
                require(trace[-1], ["error", reason], f"{label} one failure terminal")
                require(sample["delivered"], "typed-failure" if side == "rust" else "message", f"{label} failure boundary")
            else:
                require(trace, [*prefix, *([["text_delta"]] * (chunks - 1)), ["text_end"], ["done", "stop"]],
                        f"{label} full queue")
                require(sample["delivered"], "message", f"{label} success")
                usage = sample["usage"]
                require(usage, [10, 5, 0, 0, None if side == "rust" and route["family"] == "anthropic" else 15],
                        f"{label} reported usage")
        require(peer["faults"], [], f"{label} peer validations")
        for field, expected in (("requests", count), ("released", count), ("sockets", 0), ("open", 0),
                                ("keyHeaders", count),
                                ("interrupted", count if mode == "cancel" else 0),
                                ("upgrades", count if transport == "websocket" else 0),
                                ("rejected", count if transport == "auto" else 0)):
            require(peer[field], expected, f"{label} peer {field}")
        require(0 < peer["peak"] <= count, True, f"{label} peer activity")
        wire = peer["first"]
        require(wire["key"], f"{row['command']['key_prefix']}/0", f"{label} sampled request identity")
        require(wire["kind"], transports[transport], f"{label} transport")
        observed = deepcopy(wire)
        if route.get("http2"):
            require(wire["http_version"], "2.0", f"{label} negotiated HTTP/2")
            require(sum(peer["resets"].values()), count if mode == "cancel" else 0, f"{label} HTTP/2 reset count")
            require(set(peer["resets"]) <= {"0", "8"}, True, f"{label} HTTP/2 reset code")
            authorization = wire["headers"]["authorization"]
            if side == "pi":
                require("SignedHeaders=:authority;" in authorization, True, f"{label} signed authority")
                observed["headers"]["authorization"] = authorization.replace("SignedHeaders=:authority;", "SignedHeaders=host;")
        if route["family"] == "pi":
            expected_session = observed["body"]["options"].pop("sessionId")
            require(expected_session, wire["key"], f"{label} gateway session")
        if route["api"] == "azure-openai-responses":
            expected_key = wire["key"][:64] if side == "pi" else None
            require(observed["body"].pop("prompt_cache_key", None), expected_key, f"{label} documented Azure cache key")
        bodies[side] = normalized_request(observed, {
            "route": route, "prompt": wire["key"], "max_tokens": policy["max_tokens"],
        }, "text", side)
    require(bodies["rust"], bodies["pi"], "paired decoded request")
    if not abandoned:
        require(samples["rust"]["trace"], samples["pi"]["trace"], "paired public event order")


def load_inputs():
    return json.loads(POLICY_FILE.read_text(encoding="utf-8")), routes()


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def create_loopback_certificate(output):
    directory = output / "tls"
    directory.mkdir()
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=directory, check=True, capture_output=True)
    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
            "-subj", "/CN=opi resource replay root", "-addext", "basicConstraints=critical,CA:TRUE",
            "-keyout", "ca.key", "-out", "ca.pem")
    openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=127.0.0.1",
            "-keyout", "loopback.key", "-out", "loopback.csr")
    (directory / "loopback.ext").write_text(
        "basicConstraints=critical,CA:FALSE\nsubjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n",
        encoding="ascii",
    )
    openssl("x509", "-req", "-in", "loopback.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
            "-CAcreateserial", "-days", "2", "-extfile", "loopback.ext", "-out", "loopback.pem")
    return [(directory / name).resolve() for name in ("ca.pem", "loopback.pem", "loopback.key")]


def run(args):
    policy, route_table = load_inputs()
    route = {**route_table[args.lane], "key": policy["synthetic_codex_key"] if
             route_table[args.lane]["auth"] == "codex" else policy["synthetic_key"]}
    output = args.output
    output.mkdir(parents=True, exist_ok=False)
    suite = ("index", "models", "utils/event-stream", "session-resources", f"api/{route['api']}")
    manifest = {
        "pi": verify_baseline(args.snapshot, tuple(f"packages/ai/src/{name}.ts" for name in suite),
                              tuple(("ai", f"{name}.js") for name in suite)),
        "rust": subprocess.check_output(["rustc", "-Vv"], text=True).strip(),
        "platform": platform.platform(), "rust_sha256": file_hash(args.rust),
        "cargo_lock_sha256": file_hash(REPO_ROOT / "Cargo.lock"),
        "policy_sha256": file_hash(POLICY_FILE), "wire_sha256": file_hash(WIRE_FILE),
        "short": args.short, "lane": args.lane, "route": route,
    }
    write_json(output / "manifest.json", manifest)
    pi_command = ["node", "--expose-gc", "--experimental-import-meta-resolve",
                  str(TOOLS / "performance/observe_transport_soak.mjs"), str(args.snapshot.parent)]
    pi_env = []
    peer_arguments = []
    rust_route = route
    if route["family"] == "bedrock":
        # Smithy caches shared-profile file reads even with inline SigV4
        # credentials. Existing empty files isolate the signed transport
        # from the separately observed missing-file baseline.
        config = (output / "aws-config").resolve()
        credentials = (output / "aws-credentials").resolve()
        for profile in (config, credentials):
            profile.write_text("[default]\n", encoding="utf-8")
        pi_env.extend([f"AWS_CONFIG_FILE={config}", f"AWS_SHARED_CREDENTIALS_FILE={credentials}"])
    if route.get("http2"):
        root, cert, key = create_loopback_certificate(output)
        pi_env.append(f"NODE_EXTRA_CA_CERTS={root}")
        peer_arguments = [str(cert), str(key)]
        rust_route = {**route, "tls_root": str(root)}
    if pi_env:
        pi_command = ["env", *pi_env, *pi_command]
    with ExitStack() as stack:
        clients = {
            "pi": Child(pi_command, "pi", output, stack),
            "rust": Child([str(args.rust), "--ignored", "--exact", TEST, "--nocapture", "--test-threads=1"],
                          "rust", output, stack),
        }
        peers = {
            side: Child(["node", str(TOOLS / "performance/peer_transport_soak.mjs"), str(args.snapshot.parent), *peer_arguments],
                        f"peer-{side}", output, stack) for side in SIDES
        }
        require(clients["rust"].send(), {"release": True, "full": args.lane != "anthropic-single-feature"}, "Rust profile")
        locator = clients["pi"].send()["entry"]
        require(Path(locator.removeprefix("file://")).resolve(),
                (args.snapshot.parent / "node_modules/@earendil-works/pi-ai/dist/index.js").resolve(), "Pi SDK resolution")
        for side in SIDES:
            origin = peers[side].send()["origin"]
            suffix = route.get("rust_suffix", route["suffix"]) if side == "rust" else route["suffix"]
            require(clients[side].send({
                "op": "configure", **policy, "route": {**(rust_route if side == "rust" else route), "base": origin + suffix},
                "transport": route.get("transport", "sse"), "cancel_on_start": route.get("cancel_on_start", False),
                "rust_result_provider": route.get("rust_result_provider", route["provider"]),
                "http2": route.get("http2", False),
            }), {"ready": True}, f"configure {side}")
        if route.get("http2"):
            write_json(output / "cold.json", {side: clients[side].send({"op": "baseline"}) for side in SIDES})
        log = stack.enter_context(gzip.open(output / "checkpoints.jsonl.gz", "wt", encoding="utf-8"))
        baselines = {}
        for index, (phase, command) in enumerate(plan(policy, args.short)):
            order = SIDES if index % 2 == 0 else SIDES[::-1]
            row = {"phase": phase, "command": command, "order": order}
            for side in order:
                require(peers[side].send({**policy, **command, "op": "prepare", "route": route}),
                        {"ready": True}, "peer setup")
                client = clients[side].send({**command, "op": "sample"})
                peer = peers[side].send({"op": "settle"})
                row[side] = {"client": client, "peer": peer}
                log.write(json.dumps({"partial": side, **row}) + "\n")
                log.flush()
            log.write(json.dumps(row) + "\n")
            log.flush()
            check_row(row, baselines, route, policy)
            if phase == "warmup":
                baselines = {side: clients[side].send({"op": "baseline"}) for side in SIDES}
                write_json(output / "baselines.json", baselines)
            if phase != "soak" or command["key_prefix"].endswith("/9000"):
                print(f"{args.lane} {phase} {command['key_prefix']}: pass", flush=True)
        if route.get("http2"):
            write_json(output / "release.json", {side: clients[side].send({"op": "release"}) for side in SIDES})
        for child in [*clients.values(), *peers.values()]:
            child.finish()
        write_json(output / "finish.json", {child.name: 0 for child in [*clients.values(), *peers.values()]})
    regrade(output)


def regrade(output):
    policy, route_table = load_inputs()
    manifest = json.loads((output / "manifest.json").read_text(encoding="utf-8"))
    require(manifest["policy_sha256"], file_hash(POLICY_FILE), "policy seal")
    require(manifest["wire_sha256"], file_hash(WIRE_FILE), "route seal")
    local = manifest["lane"] == "faux-minimal"
    if local:
        require(manifest.get("profile"), "no-default-features", "minimal SDK")
        exits = {"pi": 0, "rust": 0}
        planned = local_plan(policy, manifest["short"])
    else:
        route = manifest["route"]
        expected_route = route_table[manifest["lane"]]
        require(route, {**expected_route, "key": policy["synthetic_codex_key"] if
                       expected_route["auth"] == "codex" else policy["synthetic_key"]}, "lane identity")
        exits = {"pi": 0, "rust": 0, "peer-pi": 0, "peer-rust": 0}
        planned = plan(policy, manifest["short"])
    require(json.loads((output / "finish.json").read_text(encoding="utf-8")), exits, "observer and peer exits")
    baselines = json.loads((output / "baselines.json").read_text(encoding="utf-8"))
    if not local and route.get("http2"):
        cold = json.loads((output / "cold.json").read_text(encoding="utf-8"))
        dropped = json.loads((output / "release.json").read_text(encoding="utf-8"))
        for side in SIDES:
            check_cleanup(cold[side], None, side)
            check_cleanup(dropped[side], cold[side], side)
    cells = {}
    checkpoints = 0
    high_water = {side: {} for side in SIDES}
    supplemental = {"registrations_per_pattern": 0, "deferred_calls": 0}
    event_receipts = {}
    with gzip.open(output / "checkpoints.jsonl.gz", "rt", encoding="utf-8") as stream:
        rows = (json.loads(line) for line in stream)
        complete = (row for row in rows if "partial" not in row)
        for index, (row, expected) in enumerate(zip(complete, planned, strict=True)):
            phase, command = expected
            require((row["phase"], row["command"]), expected, "complete checkpoint identity")
            require(row["order"], list(SIDES if index % 2 == 0 else SIDES[::-1]), "pair order")
            bound = baselines if phase != "warmup" else {}
            if local:
                check_local(row, bound, policy)
            else:
                check_row(row, bound, route, policy)
            if phase in ("warmup", "preflight", "soak") and command["mode"] in ("normal", "cancel", "error"):
                for side in SIDES:
                    sample = row[side]["client"]["sample"]
                    expected_sample = event_receipts.setdefault((side, command["mode"]), sample)
                    require(sample, expected_sample, f"{side} {command['mode']} stable events, usage and callbacks")
            checkpoints += 1
            if phase == "soak":
                cell = f"{command['mode']}/{command['concurrency']}"
                cells[cell] = cells.get(cell, 0) + command["count"]
            elif phase == "registrations":
                supplemental["registrations_per_pattern"] += command["count"]
            elif phase == "deferred":
                supplemental["deferred_calls"] += command["count"]
            for side in SIDES:
                for field in ("rss", "fd", "threads", "heap_used"):
                    if field in row[side]["client"]["resources"]:
                        value = row[side]["client"]["resources"][field]
                        high_water[side][field] = max(value, high_water[side].get(field, 0))
    write_json(output / "result.json", {
        "lane": manifest["lane"], "checkpoint_pairs": checkpoints, "calls_per_cell_per_runtime": cells,
        "calls_per_runtime": sum(cells.values()), "baselines": baselines, "high_water": high_water,
        "supplemental": supplemental,
        "result": "preflight-pass" if manifest["short"] else "pass",
    })


def local_plan(policy, short):
    for phase, command in plan(policy, short=True):
        yield phase, {**command, "op": "sample"}
    size = policy["requests_per_checkpoint"]
    total = 16 if short else policy["requests_per_cell"]
    yield "registrations", {"op": "registrations", "count": total}
    for offset in range(0, total, size):
        yield "deferred", {"op": "deferred", "count": min(size, total - offset), "key_prefix": f"deferred/{offset}"}
    if not short:
        for phase, command in plan(policy, short=False):
            if phase == "soak":
                yield phase, {**command, "op": "sample"}


def check_local(row, baselines, policy):
    command, phase = row["command"], row["phase"]
    count = command["count"]
    for side in SIDES:
        client = row[side]["client"]
        resources = client["resources"]
        check_cleanup(resources, baselines.get(side), side)
        if side in baselines:
            require(resources["threads"], baselines[side]["threads"], f"{side} thread baseline")
        require(resources["witnesses"]["request_callbacks"], count + (phase == "registrations"),
                f"{side} observed ownership probes")
        if phase == "registrations":
            result = {"same": count, "unique": count, "while_registered": 1, "after": []}
            if side == "pi":
                result["historical_generations"] = count + 1
            require({key: value for key, value in client.items() if key != "resources"}, result,
                    f"{side} repeated provider ownership")
            continue
        require(client["count"], count, f"{side} client completed")
        if phase == "deferred":
            require(client["factory_runs"], count // 4, f"{side} ready factory runs")
            held = [count // 4] * 4 if side == "pi" else [0, count // 4, 0, 0]
            require(client["held"], held, f"{side} pending value, pending factory, completed, cancelled")
            continue
        require(client["peak"], min(count, command["concurrency"]), f"{side} Faux maximum in flight")
        sample = client["sample"]
        mode = command["mode"]
        prefix = ["start", "text_start", "text_delta"]
        require(sample["callbacks"], 1, f"{side} Faux onResponse")
        if mode in ("stop", "unread") and not command["replay"]:
            require(sample, {"trace": prefix if mode == "stop" else [],
                             "delivered": "abandoned", "callbacks": 1}, f"{side} unread Faux delivery")
            continue
        trace = sample["trace"]
        if mode == "error":
            require(trace, ["error"], f"{side} Faux failed before first event")
            text, stop = "", "error"
        elif mode == "cancel":
            require(trace, [*prefix, "error"], f"{side} Faux cancelled after first delta")
            text, stop = "abcd", "aborted"
        else:
            require(trace, [*prefix, *(["text_delta"] * (policy["text_chunks"] - 1)), "text_end", "done"],
                    f"{side} Faux complete event queue")
            text, stop = "abcdefghijklmnop", "stop"
        require((sample["text"], sample["stop"]), (text, stop), f"{side} Faux final outcome")
        require(sample["delivered"], "typed-failure" if side == "rust" and mode in ("error", "cancel") else
                "message", f"{side} Faux failure boundary")


def run_local(args):
    policy, _ = load_inputs()
    output = args.output
    output.mkdir(parents=True, exist_ok=False)
    suite = ("index", "models", "types", "utils/event-stream", "session-resources", "providers/faux")
    manifest = {
        "pi": verify_baseline(args.snapshot, tuple(f"packages/ai/src/{name}.ts" for name in suite),
                              tuple(("ai", f"{name}.js") for name in suite)),
        "rust": subprocess.check_output(["rustc", "-Vv"], text=True).strip(),
        "platform": platform.platform(), "rust_sha256": file_hash(args.rust),
        "cargo_lock_sha256": file_hash(REPO_ROOT / "Cargo.lock"),
        "policy_sha256": file_hash(POLICY_FILE), "wire_sha256": file_hash(WIRE_FILE),
        "short": args.short, "lane": args.lane, "profile": "no-default-features",
    }
    write_json(output / "manifest.json", manifest)
    with ExitStack() as stack:
        clients = {
            "pi": Child(["node", "--expose-gc", "--experimental-import-meta-resolve",
                         str(TOOLS / "performance/observe_local_resource_soak.mjs"), str(args.snapshot.parent)],
                        "pi", output, stack),
            "rust": Child([str(args.rust), "--ignored", "--exact", "observe_local_resource_soak",
                           "--nocapture", "--test-threads=1"], "rust", output, stack),
        }
        require(clients["rust"].send(), {"release": True, "minimal": True}, "release minimal Rust")
        locator = clients["pi"].send()["entry"]
        require(Path(locator.removeprefix("file://")).resolve(),
                (args.snapshot.parent / "node_modules/@earendil-works/pi-ai/dist/index.js").resolve(), "Pi SDK resolution")
        log = stack.enter_context(gzip.open(output / "checkpoints.jsonl.gz", "wt", encoding="utf-8"))
        baselines = {}
        for index, (phase, command) in enumerate(local_plan(policy, args.short)):
            order = SIDES if index % 2 == 0 else SIDES[::-1]
            row = {"phase": phase, "command": command, "order": order}
            for side in order:
                row[side] = {"client": clients[side].send(command)}
                log.write(json.dumps({"partial": side, **row}) + "\n")
                log.flush()
            log.write(json.dumps(row) + "\n")
            log.flush()
            check_local(row, baselines, policy)
            if phase == "warmup":
                baselines = {side: clients[side].send({"op": "baseline"}) for side in SIDES}
                write_json(output / "baselines.json", baselines)
            if phase != "soak" or command["key_prefix"].endswith("/9000"):
                print(f"{args.lane} {phase} {command.get('key_prefix', command['op'])}: pass", flush=True)
        for child in clients.values():
            child.finish()
        write_json(output / "finish.json", {child.name: 0 for child in clients.values()})
    regrade(output)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--snapshot", type=Path)
    parser.add_argument("--rust", type=Path)
    parser.add_argument("--lane", choices=(*routes(), "faux-minimal"))
    parser.add_argument("--short", action="store_true")
    parser.add_argument("--regrade", action="store_true")
    args = parser.parse_args()
    if not hasattr(signal, "SIGALRM"):
        parser.error("transport soak requires a host with SIGALRM")
    signal.signal(signal.SIGALRM, timeout)
    if args.regrade:
        regrade(args.output)
    elif args.lane == "faux-minimal":
        run_local(args)
    else:
        run(args)
