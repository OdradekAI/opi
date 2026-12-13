#!/usr/bin/env python3
"""Run both opi-agent guides against exact packaged candidates and loopback SSE."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import threading
import tomllib
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

from package_slice import check_cargo_configs, controlled_environment
from run_early_package_proof import REPO, unpack_package, validate_paths
from run_readme_examples import execution_environment


CRATES = ("opi-agent", "opi-ai", "opi-telemetry")
GUIDES = ("README.md", "README.zh.md")
EXAMPLES = ("stream_text", "authorized_tool")
MODEL = "claude-sonnet-4-5"
EXAMPLE_KEY = "opi-agent-synthetic-key"
ANTHROPIC_PATH = "/v1/messages?beta=true"
PROXY_FIXTURE = Path(__file__).with_name("fixtures") / "agent_stream_proxy"


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def guide_manifests(path):
    guide = path.read_text(encoding="utf-8")
    manifests = re.findall(r"^```toml\n(\[package\]\n.*?)^```$", guide, re.MULTILINE | re.DOTALL)
    if len(manifests) != len(EXAMPLES) or any(
        f"](examples/{example}.rs)" not in guide for example in EXAMPLES
    ):
        raise ValueError(f"{path.name} must include both runnable manifests and example links")
    return manifests


def sse(*, text=None, tool=False):
    message = {
        "id": "msg_tool" if tool else "msg_text",
        "type": "message",
        "role": "assistant",
        "model": MODEL,
        "content": [],
        "stop_reason": None,
        "usage": {"input_tokens": 8, "output_tokens": 0},
    }
    if tool:
        block = {"type": "tool_use", "id": "toolu_double", "name": "double", "input": {}}
        delta = {"type": "input_json_delta", "partial_json": json.dumps({"n": 21})}
    else:
        block = {"type": "text", "text": ""}
        delta = {"type": "text_delta", "text": text}
    events = [
        {"type": "message_start", "message": message},
        {"type": "content_block_start", "index": 0, "content_block": block},
        {"type": "content_block_delta", "index": 0, "delta": delta},
        {"type": "content_block_stop", "index": 0},
        {"type": "message_delta", "delta": {"stop_reason": "tool_use" if tool else "end_turn"},
         "usage": {"output_tokens": 3}},
        {"type": "message_stop"},
    ]
    return "".join(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n" for event in events).encode()


@contextmanager
def peer(responses):
    requests = []

    class Handler(BaseHTTPRequestHandler):
        timeout = 15

        def log_message(self, *_args):
            pass

        def do_POST(self):
            length = int(self.headers["content-length"])
            payload = json.loads(self.rfile.read(length))
            index = len(requests)
            requests.append({
                "path": self.path,
                "synthetic_key": self.headers.get("x-api-key") == EXAMPLE_KEY,
                "body": payload,
            })
            if index >= len(responses):
                self.send_error(400, "unexpected request")
                return
            body = responses[index]
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with HTTPServer(("127.0.0.1", 0), Handler) as server:
        worker = threading.Thread(target=server.serve_forever)
        worker.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", requests
        finally:
            server.shutdown()
            worker.join()


def check_execution(stdout, requests, text, decision):
    expected = [text, "Agent finished"]
    if decision is not None:
        expected.append(f"executions={int(decision == 'allow')}")
    if stdout.splitlines() != expected:
        raise ValueError(f"wrong stream, terminal, or execution count: {stdout!r}")
    if len(requests) != (1 if decision is None else 2) or any(
        request["path"] != ANTHROPIC_PATH
        or not request["synthetic_key"]
        or request["body"].get("model") != MODEL
        or request["body"].get("stream") is not True
        for request in requests
    ):
        raise ValueError("the example did not execute the expected Anthropic requests")
    if decision is None:
        if requests[0]["body"].get("tools"):
            raise ValueError("the text example unexpectedly advertised a tool")
        return
    tools = requests[0]["body"]["tools"]
    if len(tools) != 1 or tools[0]["name"] != "double":
        raise ValueError("the tool request did not advertise the registered tool")
    blocks = [
        block for message in requests[1]["body"]["messages"]
        for block in message["content"] if isinstance(block, dict)
    ]
    calls = [block for block in blocks if block["type"] == "tool_use"]
    results = [block for block in blocks if block["type"] == "tool_result"]
    if (len(calls) != 1 or calls[0]["id"] != "toolu_double"
            or calls[0]["name"] != "double" or calls[0]["input"] != {"n": 21}
            or len(results) != 1 or results[0]["tool_use_id"] != "toolu_double"):
        raise ValueError("the second request lost the call or its correlated result")
    want_error = decision == "deny"
    want_text = "The application did not authorize this tool." if want_error else "42"
    if bool(results[0].get("is_error")) != want_error or results[0]["content"] != want_text:
        raise ValueError(f"the model saw the wrong tool result: {results[0]!r}")


def check_graph(metadata, packages):
    local = {package["manifest_path"] for package in metadata["packages"] if package["source"] is None}
    resolved = {node["id"]: node["features"] for node in metadata["resolve"]["nodes"]}
    allowed = {Path(metadata["workspace_root"]) / "Cargo.toml"}
    features = {}
    for name, path in packages.items():
        manifest = path / "Cargo.toml"
        allowed.add(manifest)
        candidates = [package for package in metadata["packages"] if package["name"] == name]
        if len(candidates) != 1 or Path(candidates[0]["manifest_path"]) != manifest:
            raise ValueError(f"consumer did not resolve packaged {name}")
        features[name] = resolved[candidates[0]["id"]]
    if {Path(path) for path in local} != allowed:
        raise ValueError("unexpected local dependency in packaged graph")
    if not {"default", "builtins", "telemetry-tracing"} <= set(features["opi-ai"]):
        raise ValueError("onboarding did not resolve opi-ai default built-ins and telemetry")
    return features


def verify_pi_install(install):
    """Bind the imported package trees to the four previously frozen tarballs."""
    expected = {
        "pi-agent-core": "cf6fea7baf3526d8ea47d8538cd596be5b49d82e46ce9f7228b815230ffdcfd0",
        "pi-ai": "192c407bd69c06358c68519aa6290adc8362b132bee9117480c7604456d5073b",
        "pi-schema": "b3409305a532c0b2b69617befb197126d75d489310dfcc9c6e4d1da929a50476",
        "pi-telemetry": "38b6517629455dd964c745ad5685460d207ba1da695ee9bef9b76106f4d8fe17",
    }
    for name, digest in expected.items():
        archive = install / f"earendil-works-{name}-1.6.1.tgz"
        if sha256(archive) != digest:
            raise ValueError(f"Pi {name} archive differs from the frozen 1.6.1 package")
        package = install / "node_modules" / "@earendil-works" / name
        with tarfile.open(archive, "r:gz") as sealed:
            for item in sealed:
                if not item.isreg():
                    continue
                relative = Path(item.name).relative_to("package")
                if relative.is_absolute() or ".." in relative.parts:
                    raise ValueError("invalid Pi package member")
                with sealed.extractfile(item) as contents:
                    if (package / relative).read_bytes() != contents.read():
                        raise ValueError(f"installed Pi {name} differs from its package at {relative}")
    return sha256(install / "package-lock.json")


def run_proxy_replay(run, scratch, install, packages, patch, version, platform, runtime_env,
                     release=False):
    lock_sha = verify_pi_install(install)
    consumer = scratch / "proxy"
    (consumer / "src/bin").mkdir(parents=True)
    manifest = f"""[package]
name = "opi-packaged-pi-proxy"
version = "0.0.0"
edition = "2024"

[dependencies]
opi-agent = "={version}"
opi-ai = "={version}"
tokio = {{ version = "1", features = ["macros", "rt-multi-thread"] }}
serde_json = "1"
futures-util = "0.3"
"""
    (consumer / "Cargo.toml").write_text(manifest + patch, encoding="utf-8")
    shutil.copyfile(packages["opi-agent"] / "examples/proxy_text.rs", consumer / "src/bin/proxy_text.rs")
    shutil.copyfile(PROXY_FIXTURE / "wire_probe.rs", consumer / "src/bin/wire_probe.rs")
    run("proxy-lock", ["cargo", "generate-lockfile", "--offline"], consumer)
    raw_graph = run("proxy-metadata", ["cargo", "metadata", "--offline", "--locked", "--format-version",
                                      "1", "--filter-platform", platform], consumer)
    features = check_graph(json.loads(raw_graph), packages)
    command = ["cargo", "build", "--offline", "--locked", "--bins", "--message-format=json"]
    if release:
        command.append("--release")
    build = run("proxy-build", command, consumer)
    artifacts = {}
    for line in build.splitlines():
        record = json.loads(line)
        if record.get("reason") == "compiler-artifact" and record.get("executable"):
            artifacts[record["target"]["name"]] = record["executable"]
    raw = run("proxy-paired", ["node", str(PROXY_FIXTURE / "replay.mjs"), str(install),
                              artifacts["wire_probe"], artifacts["proxy_text"]], consumer, runtime_env)
    trace = json.loads(raw)
    return {
        "paired_cases": len(trace["traces"]),
        "paired_agent_lifecycle_cases": len(trace["agentTraces"]),
        "scenarios": sorted({row["scenario"] for row in trace["traces"]}),
        "agent_delta_before_terminal": trace["agent"]["deltaBeforeTerminal"],
        "features": features,
        "consumer_lock_sha256": sha256(consumer / "Cargo.lock"),
        "pi_consumer_lock_sha256": lock_sha,
        "executables_sha256": {name: sha256(Path(binary)) for name, binary in artifacts.items()},
        "trace_sha256": sha256(scratch / "proxy-paired.stdout"),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--scratch", type=Path, required=True, help="new external evidence directory")
    parser.add_argument("--target-dir", type=Path, required=True, help="persistent Opi Cargo cache")
    parser.add_argument("--pi-install", type=Path, help="frozen 1.6.1 npm tarballs and their installed consumer")
    parser.add_argument("--release", action="store_true", help="run the packaged examples in the release profile")
    parser.add_argument("--frozen", type=Path, help="reuse previously frozen .crate artifacts and workspace lock")
    args = parser.parse_args()
    scratch, target = args.scratch.resolve(), args.target_dir.resolve()
    try:
        validate_paths(REPO, scratch, target, allow_unmarked=True)
        env = controlled_environment(dict(os.environ), target)
        check_cargo_configs(env, [REPO, scratch, *(scratch / guide for guide in ("en", "zh"))])
    except (OSError, ValueError) as error:
        parser.error(str(error))
    scratch.mkdir(parents=True)
    env.setdefault("CARGO_BUILD_JOBS", "4")
    runtime_env, _ = execution_environment(env)
    runtime_env["ANTHROPIC_API_KEY"] = EXAMPLE_KEY
    for name in ("ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_OAUTH_TOKEN"):
        runtime_env.pop(name, None)
    evidence = {"verdict": "FAIL", "packages": {}, "runs": [], "steps": []}

    def run(name, command, cwd=REPO, override_env=None):
        result = subprocess.run(
            command, cwd=cwd, env=env if override_env is None else override_env,
            capture_output=True, encoding="utf-8", errors="replace", timeout=1800,
        )
        (scratch / f"{name}.stdout").write_text(result.stdout, encoding="utf-8")
        (scratch / f"{name}.stderr").write_text(result.stderr, encoding="utf-8")
        evidence["steps"].append({"name": name, "command": command, "cwd": str(cwd),
                                  "exit": result.returncode})
        if result.returncode:
            raise ValueError(f"{name} exited {result.returncode}, see {scratch / (name + '.stderr')}")
        return result.stdout

    lease = [sys.executable, str(REPO / "scripts/opi-cargo-cache.py"), "lease"]
    owner = ["--target", str(target), "--pid", str(os.getpid())]
    leased = False
    try:
        run("lease-start", [*lease, "start", *owner])
        leased = True
        evidence["head"] = run("workspace-head", ["git", "rev-parse", "HEAD"]).strip()
        evidence["rustc"] = run("rustc", ["rustc", "-vV"])
        evidence["cargo"] = run("cargo", ["cargo", "-vV"])
        evidence["node"] = run("node", ["node", "--version"]).strip() if args.pi_install else None
        evidence["profile"] = "release" if args.release else "dev"
        workspace_lock = scratch / "workspace.Cargo.lock"
        frozen = args.frozen.resolve() if args.frozen else None
        shutil.copyfile(frozen / workspace_lock.name if frozen else REPO / "Cargo.lock", workspace_lock)
        evidence["workspace_lock_sha256"] = sha256(workspace_lock)
        version = tomllib.loads((REPO / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]
        if not frozen:
            command = ["cargo", "package", "--locked", "--offline", "--no-verify", "--allow-dirty"]
            for name in CRATES:
                command += ["-p", name]
            run("package", command)
        packages = {}
        for name in CRATES:
            prefix = f"{name}-{version}"
            archive = scratch / f"{prefix}.crate"
            shutil.copyfile((frozen or target / "package") / archive.name, archive)
            packages[name] = unpack_package(archive, scratch / "unpacked", prefix)
            evidence["packages"][name] = {"file": archive.name, "sha256": sha256(archive),
                                          "lock_sha256": sha256(packages[name] / "Cargo.lock")}
        if not frozen and sha256(REPO / "Cargo.lock") != evidence["workspace_lock_sha256"]:
            raise ValueError("workspace lock changed while freezing the packages")

        agent = packages["opi-agent"]
        manuals = [guide_manifests(agent / guide) for guide in GUIDES]
        if manuals[0] != manuals[1]:
            raise ValueError("the English and Chinese onboarding manifests differ")
        patch = "\n[patch.crates-io]\n" + "".join(
            f"{name} = {{ path = {json.dumps(path.as_posix())} }}\n"
            for name, path in packages.items()
        )
        platform = next(line.split()[1] for line in evidence["rustc"].splitlines()
                        if line.startswith("host: "))
        if args.pi_install:
            evidence["proxy"] = run_proxy_replay(run, scratch, args.pi_install.resolve(), packages, patch,
                                                 version, platform, runtime_env, args.release)
        for language, manifests in zip(("en", "zh"), manuals, strict=True):
            for example, manifest in zip(EXAMPLES, manifests, strict=True):
                key = f"{language}-{example}"
                consumer = scratch / language / example
                (consumer / "src").mkdir(parents=True)
                (consumer / "Cargo.toml").write_text(manifest + patch, encoding="utf-8")
                shutil.copyfile(agent / "examples" / f"{example}.rs", consumer / "src" / "main.rs")
                run(f"{key}-lock", ["cargo", "generate-lockfile", "--offline"], consumer)
                raw_graph = run(f"{key}-metadata", ["cargo", "metadata", "--offline", "--locked",
                                "--format-version", "1", "--filter-platform", platform], consumer)
                features = check_graph(json.loads(raw_graph), packages)
                cases = [(None, "One, two, three.") if example == "stream_text" else ("allow", "The answer is 42.")]
                if example == "authorized_tool":
                    cases.append(("deny", "Permission denied."))
                for decision, text in cases:
                    case = f"{key}-{decision}" if decision else key
                    responses = [sse(text=text)] if decision is None else [sse(tool=True), sse(text=text)]
                    with peer(responses) as (url, requests):
                        env_for_case = dict(runtime_env, OPI_AGENT_EXAMPLE_BASE_URL=url)
                        command = ["cargo", "run", "--quiet", "--offline", "--locked"]
                        if args.release:
                            command.append("--release")
                        if decision:
                            command += ["--", f"--{decision}"]
                        try:
                            outcome = run(case, command, consumer, env_for_case)
                        finally:
                            (scratch / f"{case}-requests.json").write_text(
                                json.dumps(requests, indent=2), encoding="utf-8"
                            )
                    check_execution(outcome, requests, text, decision)
                    evidence["runs"].append({
                        "case": case, "requests": len(requests), "stdout": outcome,
                        "features": features, "lock_sha256": sha256(consumer / "Cargo.lock"),
                        "example_sha256": sha256(consumer / "src" / "main.rs"),
                    })
        evidence["verdict"] = "PASS"
    except (OSError, ValueError, KeyError, subprocess.TimeoutExpired) as error:
        evidence["error"] = str(error)
        print(error, file=sys.stderr)
    finally:
        try:
            if leased:
                run("lease-end", [*lease, "end", *owner])
        finally:
            (scratch / "evidence.json").write_text(json.dumps(evidence, indent=2), encoding="utf-8")
    print(f"{evidence['verdict']}: {len(evidence['runs'])} cases, {scratch / 'evidence.json'}")
    return int(evidence["verdict"] != "PASS")


if __name__ == "__main__":
    sys.exit(main())
