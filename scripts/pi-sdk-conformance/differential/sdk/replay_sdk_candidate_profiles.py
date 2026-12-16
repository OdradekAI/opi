"""Pair the packaged AI profiles' first local completion without timing it."""

from __future__ import annotations

import argparse
from contextlib import contextmanager
import json
from pathlib import Path
from queue import Queue
import subprocess
from threading import Thread
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import REPO_ROOT, file_hash, require, runtime_environment
from performance.measure_cold_start_q05 import OBSERVER, POLICY, check_pair, read_json, sample_order
from performance.measure_wire_q05 import PEER, PREFIX, FIXTURE, route_fixture
from pi_release import verify_pi_install


@contextmanager
def wire_peer(install, output):
    with (output / "peer.stderr").open("wb") as stderr, subprocess.Popen(
        ["node", str(PEER), str(install)], cwd=REPO_ROOT, env=runtime_environment(),
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=stderr, encoding="utf-8",
    ) as process:
        received = Queue()

        def read_peer():
            try:
                for line in process.stdout:
                    if line.startswith(PREFIX):
                        received.put(json.loads(line[len(PREFIX):]))
            finally:
                received.put(None)

        reader = Thread(target=read_peer)
        reader.start()

        def exchange(command=None):
            if command is not None:
                process.stdin.write(json.dumps(command) + "\n")
                process.stdin.flush()
            result = received.get(timeout=15)
            if result is None:
                raise ValueError(f"peer exited while waiting for {command!r}")
            return result

        try:
            yield exchange
            require(exchange({"op": "finish"}), {"finished": True}, "peer completion")
            process.stdin.close()
            require(process.wait(timeout=15), 0, "peer exit")
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            reader.join(timeout=15)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--install", type=Path, required=True)
    parser.add_argument("--minimum", type=Path, required=True)
    parser.add_argument("--single", type=Path, required=True)
    parser.add_argument("--full", type=Path, required=True)
    parser.add_argument("--catalog", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    policy, wire = read_json(POLICY), read_json(FIXTURE)
    route = wire["routes"]["anthropic-messages-sse"]
    install = args.install.resolve(strict=True)
    lock = verify_pi_install(install)
    catalog = args.catalog.resolve(strict=True)
    binaries = {name: getattr(args, name).resolve(strict=True) for name in policy["configurations"]}
    output = args.output.resolve()
    output.mkdir(parents=True)
    traces = []
    with wire_peer(install, output) as peer:
        origin = peer()["origin"]
        fixture = route_fixture(wire, route, origin)
        env = runtime_environment() | {"ANTHROPIC_API_KEY": fixture["route"]["key"]}
        for name, configuration in policy["configurations"].items():
            inputs = [configuration["model"], fixture["prompt"], fixture["text"], str(fixture["max_tokens"])]
            commands = {
                "pi": ["node", "--experimental-import-meta-resolve", str(OBSERVER), str(install), name, origin, *inputs],
                "rust": [str(binaries[name]), origin, str(catalog), *inputs],
            }
            for index in range(policy["preflight_pairs"]):
                row = {"configuration": name, "pair": index, "order": sample_order(index)}
                for runtime in row["order"]:
                    require(peer({"op": "prepare", "route": fixture["route"], "chunks": fixture["chunks"],
                                  "workload": "text", "trace": True}), {"prepared": True}, "peer ready")
                    command = commands[runtime]
                    child = subprocess.run(command, cwd=output, env=env, capture_output=True, timeout=15)
                    capture = output / f"{name}-{index}-{runtime}"
                    capture.with_suffix(".stdout").write_bytes(child.stdout)
                    capture.with_suffix(".stderr").write_bytes(child.stderr)
                    require(child.returncode, 0, f"{name} {runtime} exit ({capture.name})")
                    row[runtime] = {"command": command, "answer": json.loads(child.stdout), "peer": peer({"op": "observed"})}
                check_pair(row, configuration, fixture, "preflight")
                traces.append(row)
    (output / "report.json").write_text(json.dumps({
        "pi_lock_sha256": lock, "policy_sha256": file_hash(POLICY), "catalog_sha256": file_hash(catalog),
        "binaries_sha256": {name: file_hash(path) for name, path in binaries.items()}, "pairs": traces,
    }, indent=2) + "\n", encoding="utf-8")
    print(f"{len(traces)} paired first results verified", flush=True)


if __name__ == "__main__":
    main()
