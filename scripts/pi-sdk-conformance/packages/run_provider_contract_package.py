"""Run one provider contract from the actual SDK archive in both feature profiles."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from packages import run_early_package_proof as shared
from packages.package_slice import check_cargo_configs, controlled_environment
from packages.run_readme_examples import check_opi_feature_profile

REPO = Path(__file__).resolve().parents[3]


SCOPES = {
    "anthropic_repeated_message_stop": "Anthropic message_stop repeated usage and tail observer ordering",
    "bedrock_pending_metadata": "Bedrock pending Done and repeated metadata",
    "gemini_repeated_finish": "Gemini repeated finishReason and tail usage ordering",
    "mistral_repeated_finish": "Mistral repeated finish, usage-only tail, observer failure and release ordering",
    "openai_chat_response_observer": "OpenAI Chat response observer failure, response release and subsequent request",
    "openai_choice_usage": "OpenAI-compatible choice-level usage fallback",
    "pi_messages_terminal": "Pi Messages terminal metadata, repeated done, raw observer failure and release ordering",
    "responses_repeated_terminal": "OpenAI Responses repeated terminal usage and tail observer ordering",
}
WIREMOCK = {"gemini_repeated_finish", "mistral_repeated_finish", "openai_chat_response_observer", "pi_messages_terminal"}


def check_execution(case: str, stdout: str) -> None:
    match = re.search(r"test result: ok\. (\d+) passed; 0 failed; 0 ignored; 0 measured;", stdout)
    count = int(match.group(1)) if match else 0
    exact = {"bedrock_pending_metadata": 1, "openai_choice_usage": 3, "responses_repeated_terminal": 1}
    minimum = 2 if case == "pi_messages_terminal" else 1
    if count < minimum or (case in exact and count != exact[case]):
        raise ValueError(f"unexpected number of successful {case} tests: {count}")


def consumer_manifest(case: str, package: Path) -> str:
    consumer = {"bedrock_pending_metadata": "bedrock-pending", "openai_choice_usage": "openai-choice"}
    name = consumer.get(case, case.replace("_", "-"))
    manifest = (
        f'[package]\nname="opi-{name}-consumer"\nversion="0.0.0"\nedition="2024"\n[workspace]\n'
        '[dependencies]\n'
        f'opi-ai={{path={json.dumps(package.as_posix())},default-features=false,features=["builtins"]}}\n'
        'serde_json="=1.0.149"\n'
    )
    if case != "openai_choice_usage":
        manifest += 'futures-util="=0.3.32"\n'
        if case in WIREMOCK:
            manifest += 'wiremock="=0.6.5"\n'
        manifest += (
            'tokio-util="=0.7.18"\n'
            'tokio={version="=1.52.3",features=["macros","rt-multi-thread"]}\n'
        )
    return manifest + '[features]\ncaller-defaults=["opi-ai/default"]\n'


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--case", required=True, choices=SCOPES, help="Cargo test target")
    for name in ("scratch", "target-dir", "evidence-output"):
        parser.add_argument("--" + name, type=Path, required=True)
    args = parser.parse_args()
    case = args.case
    scratch, target, output = (p.resolve() for p in (args.scratch, args.target_dir, args.evidence_output))
    if output.exists():
        parser.error(f"refusing to overwrite evidence: {output}")
    shared.validate_paths(REPO, scratch, target)
    env = controlled_environment(dict(os.environ), target)
    env.setdefault("CARGO_BUILD_JOBS", "4")
    configs = check_cargo_configs(env, [REPO, scratch / "consumer", scratch / "package"])
    scratch.mkdir(parents=True)
    evidence = {
        "verdict": "FAIL",
        "case": case,
        "scope": f"{SCOPES[case]} consumed from actual SDK archives in builtins/no-tracing and defaults profiles",
        "steps": [], "profiles": [], "cargo_configs": configs,
    }
    candidate = None

    def run(name: str, command: list[str], cwd: Path) -> str:
        if candidate is not None:
            command = candidate.command(command)
        started = time.monotonic()
        result = subprocess.run(command, cwd=cwd, env=env, capture_output=True, timeout=3600)
        row = {"name": name, "command": command, "exit": result.returncode, "seconds": round(time.monotonic() - started, 2)}
        for label in ("stdout", "stderr"):
            path = scratch / f"{name}.{label}"
            path.write_bytes(getattr(result, label))
            row[label] = {"path": str(path), "sha256": hashlib.sha256(path.read_bytes()).hexdigest()}
        evidence["steps"].append(row)
        if result.returncode:
            raise ValueError(f"{name} failed; see {scratch}")
        return result.stdout.decode("utf-8")

    lease = [sys.executable, str(REPO / "scripts/opi-cargo-cache.py"), "lease"]
    leased = False
    try:
        run("lease-start", lease + ["start", "--target", str(target), "--pid", str(os.getpid())], REPO)
        leased = True
        package, evidence["package"], candidate = shared.package_sdk(run, scratch, target)
        consumer = scratch / "consumer"
        (consumer / "tests" / "data").mkdir(parents=True)
        fixture = "bedrock-repeated-metadata" if case == "bedrock_pending_metadata" else case.replace("_", "-")
        files = [f"tests/{case}.rs", f"tests/data/{fixture}.json"]
        evidence["executed_sources"] = {}
        for name in files:
            archive = package / name
            source = REPO / "crates/opi-ai" / name
            if archive.read_bytes() != source.read_bytes():
                raise ValueError(f"archive source mismatch: {name}")
            shutil.copyfile(archive, consumer / name)
            evidence["executed_sources"][name] = hashlib.sha256(archive.read_bytes()).hexdigest()
        manifest = consumer_manifest(case, package)
        (consumer / "Cargo.toml").write_text(manifest, encoding="utf-8", newline="\n")
        run("lock", ["cargo", "generate-lockfile", "--offline"], consumer)
        for defaults in (False, True):
            name = "defaults" if defaults else "builtins-no-tracing"
            flags = ["--features", "caller-defaults"] if defaults else []
            metadata = json.loads(run(name + "-metadata", ["cargo", "metadata", "--offline", "--locked", "--format-version", "1", *flags], consumer))
            telemetry_id = candidate.verify_graph(metadata)
            telemetry_features = next(node["features"] for node in metadata["resolve"]["nodes"] if node["id"] == telemetry_id)
            evidence["profiles"].append({"name": name, **check_opi_feature_profile(metadata, package, defaults), "telemetry_features": sorted(telemetry_features)})
            run(name + "-clippy", ["cargo", "clippy", "--offline", "--locked", "--tests", *flags, "--", "-D", "warnings"], consumer)
            stdout = run(name + "-tests", ["cargo", "test", "--offline", "--locked", "--test", case,
                                           *flags, "--", "--nocapture"], consumer)
            check_execution(case, stdout)
        evidence["verdict"] = "PASS"
    finally:
        if leased:
            run("lease-end", lease + ["end", "--target", str(target), "--pid", str(os.getpid())], REPO)
        evidence["runner_sha256"] = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()
        output.parent.mkdir(parents=True, exist_ok=True)
        with output.open("x", encoding="utf-8") as stream:
            stream.write(json.dumps(evidence, indent=2) + "\n")
    print(json.dumps({"verdict": evidence["verdict"], "profiles": len(evidence["profiles"])}))


if __name__ == "__main__":
    main()
