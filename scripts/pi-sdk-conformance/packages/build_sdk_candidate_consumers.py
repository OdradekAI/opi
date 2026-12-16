#!/usr/bin/env python3
"""Build release consumers and retained observers from three frozen SDK crates."""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from packages.package_slice import check_cargo_configs, controlled_environment
from packages.run_agent_readme_examples import CRATES, sha256
from packages.run_early_package_proof import HARNESS, REPO, unpack_package, validate_paths
from packages.run_readme_examples import (
    CONSUMER_SOURCE, EXAMPLES, check_packaged_sources, execution_environment, parse_execution,
)

TOOLS = HARNESS / "differential" / "tools"
PROFILES = {"minimum": [], "single": ["single"], "full": ["full"]}
AI_TESTS = (
    "schema_public", "radius_builtin_catalog", "tls_contract", "oauth_openrouter",
    "catalog_personalization", "openai_codex_responses", "oauth_cli", "partial_aliases",
)


def check_resolution(raw, root, packages, expected_local):
    graph = json.loads(raw)
    resolved = {node["id"]: node["features"] for node in graph["resolve"]["nodes"]}
    local = {
        Path(package["manifest_path"]).resolve()
        for package in graph["packages"] if package["source"] is None
    }
    allowed = {root / "Cargo.toml", *(packages[name] / "Cargo.toml" for name in expected_local)}
    if local != allowed:
        raise ValueError(f"unexpected path dependencies: {sorted(str(path) for path in local ^ allowed)}")
    features = {}
    for package in graph["packages"]:
        name = package["name"]
        if name in CRATES:
            if name in features or Path(package["manifest_path"]).resolve() != packages[name] / "Cargo.toml":
                raise ValueError(f"{name} does not resolve uniquely from the frozen package")
            features[name] = sorted(resolved[package["id"]])
        elif name.startswith("opi-") and package["id"] != graph["resolve"]["root"]:
            raise ValueError(f"unexpected opi dependency: {name}")
    return features


def selected_artifacts(raw):
    for line in raw.splitlines():
        record = json.loads(line)
        if record["reason"] == "compiler-artifact" and record.get("executable"):
            yield record["target"]["name"], Path(record["executable"])


def build_consumers(args, scratch, env, run, evidence):
    frozen = args.frozen.resolve()
    seed = frozen / "workspace.Cargo.lock"
    version = args.version
    host = next(line.split()[1] for line in run("rustc", ["rustc", "-vV"]).splitlines()
                if line.startswith("host: "))
    evidence.update(host=host, workspace_lock_sha256=sha256(seed))
    run("cargo", ["cargo", "-vV"])
    run("node", ["node", "-v"])
    packages = {}
    for name in CRATES:
        archive = frozen / f"{name}-{version}.crate"
        extracted = unpack_package(archive, scratch / "crates", f"{name}-{version}")
        packages[name] = extracted.rename(extracted.with_name(name))
        evidence["archives"][name] = sha256(archive)
        shutil.copyfile(packages[name] / "Cargo.lock", scratch / f"{name}.original.lock")
    patch = scratch / "candidate.toml"
    patch.write_text("[patch.crates-io]\n" + "".join(
        f"{name} = {{ path = {json.dumps(path.as_posix())} }}\n" for name, path in packages.items()
    ), encoding="utf-8")
    evidence["cargo_configs"] = check_cargo_configs(env, [scratch, *packages.values()])
    evidence["patch_sha256"] = sha256(patch)

    def cargo(name, root, command, *, outputs=(), lock=False):
        argv = ["cargo", "--config", str(patch), *command, "--offline"]
        if lock:
            argv.append("--locked")
        output = run(name, argv, root)
        if outputs:
            artifacts = dict(selected_artifacts(output))
            folder = scratch / "bin" / name
            folder.mkdir(parents=True)
            for binary in outputs:
                original = artifacts[binary]
                destination = folder / (binary + (".exe" if os.name == "nt" else ""))
                pending = destination.with_suffix(".partial")
                shutil.copy2(original, pending)
                pending.rename(destination)
                evidence["binaries"][f"{name}/{binary}"] = {
                    "path": destination.relative_to(scratch).as_posix(), "sha256": sha256(destination),
                    "cargo_executable": str(original),
                }

    def resolve(name, root, expected_local, features=()):
        flags = ["--features", ",".join(features)] if features else []
        metadata = ["metadata", "--format-version", "1", "--filter-platform", host, *flags]
        # Seed fresh consumer locks with the known workspace versions. Cargo writes
        # the independent lock once, then every graph and executable uses --locked.
        if not (root / "Cargo.lock").exists():
            shutil.copyfile(seed, root / "Cargo.lock")
        cargo(f"{name}-resolve", root, metadata)
        cargo(f"{name}-metadata", root, metadata, lock=True)
        cargo(f"{name}-tree", root, ["tree", "-e", "features", "--target", host, *flags], lock=True)
        graph = check_resolution((scratch / f"{name}-metadata.stdout").read_text(encoding="utf-8"),
                                 root, packages, expected_local)
        shutil.copyfile(root / "Cargo.lock", scratch / f"{name}.Cargo.lock")
        evidence["graphs"][name] = {
            "features": graph, "lock_sha256": sha256(root / "Cargo.lock"),
            "metadata_sha256": sha256(scratch / f"{name}-metadata.stdout"),
            "tree_sha256": sha256(scratch / f"{name}-tree.stdout"),
        }
        return graph

    # Build archived tests as their own standalone crate, using the normalized
    # manifest, test fixtures, and candidate patches. It is safe to resolve the
    # extraction's lock because the archived bytes and original lock are kept.
    ai, agent, telemetry = (packages[name] for name in ("opi-ai", "opi-agent", "opi-telemetry"))
    linux = host == "x86_64-unknown-linux-gnu"
    if args.group == "observers":
        default_tests = list(AI_TESTS)
        if linux:
            default_tests.extend(("wire_q05", "tool_arguments_q05", "transport_soak"))
        resolve("ai-observers", ai, {"opi-telemetry"})
        test = ["test", "--release", "--no-run", "--message-format=json"]
        cargo("ai-default", ai, [*test, *(arg for name in default_tests for arg in ("--test", name))],
              outputs=default_tests, lock=True)
        cargo("ai-cli", ai, ["build", "--release", "--bin", "opi-ai", "--message-format=json"],
              outputs=("opi-ai",), lock=True)
        if linux:
            for name, flags, tests in (
                ("core", [], ("test_support_tests", "cancel_q05", "local_resource_soak")),
                ("chat", ["--features", "provider-openai-chat"], ("cancel_q05", "resource_soak")),
                ("anthropic", ["--features", "provider-anthropic"], ("transport_soak",)),
            ):
                cargo(f"ai-{name}", ai, [
                    *test, "--no-default-features", *flags,
                    *(arg for target in tests for arg in ("--test", target)),
                ], outputs=tests, lock=True)
        resolve("agent-observers", agent, {"opi-ai", "opi-telemetry"})
        cargo("agent", agent, [*test, "--test", "agent_event_contract"],
              outputs=("agent_event_contract",), lock=True)
        # The SDK reopens a profile previously written by either CLI.
        consumer = scratch / "reopen-provider"
        (consumer / "src").mkdir(parents=True)
        (consumer / "Cargo.toml").write_text(f"""[package]
name = "reopen-provider"
version = "0.0.0"
edition = "2024"
[dependencies]
opi-ai = "={version}"
secrecy = "0.10"
serde_json = "1"
time = "0.3"
tokio = {{ version = "1", features = ["rt", "macros"] }}
""", encoding="utf-8")
        shutil.copyfile(TOOLS / "auth/reopen_oauth_provider.rs", consumer / "src/main.rs")
        resolve("reopen-provider", consumer, {"opi-ai", "opi-telemetry"})
        cargo("reopen", consumer, ["build", "--release", "--message-format=json"],
              outputs=("reopen-provider",), lock=True)
        return

    def from_template(template, destination, marker):
        shutil.copytree(template, destination, ignore=shutil.ignore_patterns("target", "Cargo.lock"))
        manifest = destination / "Cargo.toml"
        manifest.write_text(manifest.read_text(encoding="utf-8").replace(
            f'"{marker}"', json.dumps(ai.as_posix())
        ), encoding="utf-8")

    if args.group == "consumers":
        for profile, flags in PROFILES.items():
            consumer = scratch / profile
            from_template(TOOLS / "cold-start-consumer", consumer, "@OPI_AI@")
            features = resolve(profile, consumer, {"opi-ai", "opi-telemetry"}, flags)
            active = set(features["opi-ai"])
            if profile == "minimum" and active:
                raise ValueError(f"minimum activated opi-ai features: {active}")
            if profile == "single" and ({f for f in active if f.startswith("provider-")}
                                        != {"provider-anthropic", "provider-protocol-common", "provider-openrouter-usage"}
                                        or "default" in active):
                raise ValueError(f"Anthropic profile expanded to another provider: {active}")
            if profile == "full" and not {"default", "builtins", "telemetry-tracing"} <= active:
                raise ValueError(f"default distribution did not enable all defaults: {active}")
            cargo(profile, consumer, ["build", "--release", "--message-format=json",
                  *(["--features", ",".join(flags)] if flags else [])],
                  outputs=("opi-ai-cold-start",), lock=True)

        catalog = scratch / "catalog"
        from_template(TOOLS / "catalog-refresh-consumer", catalog, "@OPI_AI@")
        resolve("catalog", catalog, {"opi-ai", "opi-telemetry"})
        cargo("catalog", catalog, ["build", "--release", "--message-format=json"],
              outputs=("opi-ai-catalog-refresh-q05",), lock=True)

    _examples, handbook = check_packaged_sources(REPO, ai)
    guides = scratch / "ai-guides"
    from_template(HARNESS / "consumer-readme", guides, "@PACKAGE@")
    bins = guides / "src/bin"
    bins.mkdir(parents=True)
    (bins / "handbook.rs").write_text(handbook, encoding="utf-8")
    for name in EXAMPLES:
        shutil.copyfile(ai / "examples" / name, bins / name)
    (guides / "src/main.rs").write_text(CONSUMER_SOURCE, encoding="utf-8")
    guide_flags = ("caller-default-opi-ai",)
    resolve("ai-guides", guides, {"opi-ai", "opi-telemetry"}, guide_flags)
    cargo("ai-guides", guides, ["build", "--release", "--bin", "consumer-readme",
          "--features", guide_flags[0], "--message-format=json"], outputs=("consumer-readme",), lock=True)
    runtime, _ = execution_environment(env)
    name = evidence["binaries"]["ai-guides/consumer-readme"]["path"]
    for language in ("en", "zh"):
        output = run(f"ai-guide-{language}", [str(scratch / name)], guides, runtime)
        evidence["guide_checks"][f"ai-{language}"] = parse_execution(output)["total"]

    seed_manifest = """[package]
name = "readme-telemetry"
version = "0.0.0"
edition = "2024"
[dependencies]
opi-telemetry = { version = "=%s", default-features = false }
""" % version
    guides = scratch / "telemetry-guides"
    (guides / "src").mkdir(parents=True)
    (guides / "Cargo.toml").write_text(seed_manifest, encoding="utf-8")
    shutil.copyfile(telemetry / "examples/record_request.rs", guides / "src/main.rs")
    resolve("telemetry-guides", guides, {"opi-telemetry"})
    cargo("telemetry-guides", guides, ["build", "--release", "--message-format=json"],
          outputs=("readme-telemetry",), lock=True)
    name = evidence["binaries"]["telemetry-guides/readme-telemetry"]["path"]
    for language, readme in (("en", "README.md"), ("zh", "README.zh.md")):
        if "](examples/record_request.rs)" not in (telemetry / readme).read_text(encoding="utf-8"):
            raise ValueError(f"{readme} does not link the packaged Telemetry example")
        run(f"telemetry-guide-{language}", [str(scratch / name)], guides, runtime)
        evidence["guide_checks"][f"telemetry-{language}"] = 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--frozen", type=Path, required=True, help="the three .crate files and workspace.Cargo.lock")
    parser.add_argument("--scratch", type=Path, required=True, help="fresh workspace-external evidence path")
    parser.add_argument("--target-dir", type=Path, required=True, help="persistent Cargo target")
    parser.add_argument("--version", required=True)
    parser.add_argument("--group", choices=("consumers", "guides", "observers"), required=True)
    args = parser.parse_args()
    scratch, target = args.scratch.resolve(), args.target_dir.resolve()
    try:
        validate_paths(REPO, scratch, target, allow_unmarked=True)
        env = controlled_environment(dict(os.environ), target)
    except ValueError as error:
        parser.error(str(error))
    env.setdefault("CARGO_BUILD_JOBS", "4")
    scratch.mkdir(parents=True)
    evidence = {
        "verdict": "FAIL", "group": args.group, "archives": {}, "graphs": {}, "binaries": {},
        "guide_checks": {}, "steps": [],
    }

    def run(name, command, root=scratch, overrides=None):
        print(name, flush=True)
        with (scratch / f"{name}.stdout").open("w", encoding="utf-8") as stdout, \
             (scratch / f"{name}.stderr").open("w", encoding="utf-8") as stderr:
            result = subprocess.run(command, cwd=root, env=env if overrides is None else overrides,
                                    stdout=stdout, stderr=stderr, timeout=3600)
        evidence["steps"].append({"name": name, "command": command, "cwd": str(root), "exit": result.returncode})
        if result.returncode:
            raise ValueError(f"{name} exited {result.returncode}; see {scratch / (name + '.stderr')}")
        return (scratch / f"{name}.stdout").read_text(encoding="utf-8")

    lease = [sys.executable, str(REPO / "scripts/opi-cargo-cache.py"), "lease"]
    owner = ["--target", str(target), "--pid", str(os.getpid())]
    try:
        run("lease-start", [*lease, "start", *owner])
        try:
            build_consumers(args, scratch, env, run, evidence)
        finally:
            run("lease-end", [*lease, "end", *owner])
        evidence["verdict"] = "PASS"
    except (OSError, ValueError, KeyError, subprocess.TimeoutExpired) as error:
        evidence["error"] = str(error)
        print(error, file=sys.stderr)
    finally:
        (scratch / "evidence.json").write_text(json.dumps(evidence, indent=2) + "\n", encoding="utf-8")
    return int(evidence["verdict"] != "PASS")


if __name__ == "__main__":
    raise SystemExit(main())
