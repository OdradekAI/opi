"""Replay saved Codex OAuth and WSS with pinned published Pi package bytes."""

from __future__ import annotations

import argparse
import hashlib
import json
import platform
import subprocess
import tarfile
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import REPO_ROOT, file_hash, runtime_environment
from codex.replay_codex_transport import AI_ARCHIVE, PRODUCT_DISPATCHER, write_json
from auth.replay_radius_profile import PRODUCT_LOCK, verify_product
from lifecycle.replay_telemetry import require

OBSERVER = Path(__file__).resolve().parents[1] / "tools" / "codex/observe_codex_profile.mjs"
PRODUCT_FILES = (PRODUCT_DISPATCHER, "dist/core/auth-storage.js")
AI_FILES = ("dist/index.js", "dist/models.js", "dist/auth/resolve.js", "dist/auth/oauth/openai-codex.js",
            "dist/providers/openai-codex.js", "dist/api/openai-codex-responses.js")


def verify_files(installation, package, archive_path, files):
    records = {}
    with tarfile.open(archive_path) as archive:
        for entry in files:
            with archive.extractfile(f"package/{entry}") as member:
                expected = hashlib.sha256(member.read()).hexdigest()
            require(file_hash(installation / f"node_modules/@earendil-works/{package}" / entry), expected, entry)
            records[entry] = expected
    return records


def live_issues(trace):
    issues = []
    if not trace.get("sourceUnchanged"):
        issues.append("Source login file changed during the run")
    for side in ("pi", "rust"):
        peer = trace.get(side, {})
        if peer.get("failure") or peer.get("cleanupFailure"):
            issues.append(f"{side}: observer or final cleanup failed")
        if not peer.get("droppedForReconnect"):
            issues.append(f"{side}: no open tunnel was deliberately interrupted")
        if not peer.get("cancelTunnelReleased"):
            issues.append(f"{side}: active cancellation did not release its tunnel")
        rows = peer.get("rows", {})
        for step, statuses in {"first": [200], "reuse": [], "reconnect": [200], "cancel": [200],
                               "fallback": [503, 200]}.items():
            row = rows.get(step)
            if not row:
                issues.append(f"{side}/{step}: no result")
                continue
            if [connect["status"] for connect in row["connects"]] != statuses:
                issues.append(f"{side}/{step}: unexpected CONNECT sequence")
            result = row["result"]
            callbacks = [item for item in result["callbacks"] if item.startswith("response:")]
            expected_callbacks = ["response:200"] if step == "fallback" else []
            if callbacks != expected_callbacks:
                issues.append(f"{side}/{step}: expected transport was not observed")
            events = result["events"]
            if step == "cancel":
                if not (events and events[0] == "start" and events[-1] == "error"
                        and "text_delta" in events and result["cause"] == "cancelled"):
                    issues.append(f"{side}/{step}: cancellation did not follow output")
            elif not (result["ok"] and events and events[0] == "start" and events[-1] == "done"
                      and {"text_start", "text_delta", "text_end"}.issubset(events)):
                issues.append(f"{side}/{step}: no completed model reply")
        if not all(row["authority"] == "chatgpt.com:443" and not row["originCredentialsAtProxy"]
                   and (row["status"] == 503 or row["status"] == row.get("upstreamStatus") == 200 and row["closed"])
                   for row in peer.get("tunnels", [])):
            issues.append(f"{side}: relay upstream, credential boundary or final tunnel release")
    return issues


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for label in ("product-install", "product-archive", "ai-archive", "rust-driver", "output"):
        parser.add_argument(f"--{label}", type=Path, required=True)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--fixture-tls", type=Path)
    mode.add_argument("--live-access-from", type=Path)
    parser.add_argument("--local-proxy-port", type=int)
    parser.add_argument("--rounds", type=int, default=3)
    args = parser.parse_args()
    if args.rounds < 1 or (args.live_access_from and args.rounds != 1):
        parser.error("fixture rounds must be positive and live runs are limited to one round")
    if args.live_access_from and not 0 < (args.local_proxy_port or 0) < 65_536:
        parser.error("live access requires a known local HTTP CONNECT proxy")
    if args.fixture_tls and args.local_proxy_port is not None:
        parser.error("fixture replay uses its own isolated CONNECT proxy")

    install = args.product_install.resolve(strict=True)
    _, product_files = verify_product(args.product_archive, install)
    product_files.update(verify_files(install, "pi-coding-agent", args.product_archive, PRODUCT_FILES))
    require(file_hash(args.ai_archive), AI_ARCHIVE, "Pi AI release archive")
    ai_files = verify_files(install, "pi-ai", args.ai_archive, AI_FILES)
    candidate = args.rust_driver.resolve(strict=True)
    candidate_digest = file_hash(candidate)
    mode = "fixture" if args.fixture_tls else "live"
    result = {"host": platform.platform(), "mode": mode, "rust_driver_sha256": candidate_digest,
              "node": subprocess.check_output(["node", "--version"], text=True).strip(),
              "pi_ai_archive_sha256": AI_ARCHIVE, "pi_ai_files": ai_files,
              "pi_product_archive_sha256": file_hash(args.product_archive), "pi_product_lock_sha256": PRODUCT_LOCK,
              "pi_product_files": product_files, "observer_sha256": file_hash(OBSERVER), "rounds": []}
    args.output.mkdir(parents=True, exist_ok=False)
    for index in range(1, args.rounds + 1):
        root = args.output.resolve() / f"round-{index}"
        root.mkdir()
        command = ["node", str(OBSERVER), mode, str(install), str(candidate), str(root)]
        env = runtime_environment()
        if mode == "fixture":
            certs = args.fixture_tls.resolve(strict=True)
            command.append(str(certs))
            env["NODE_EXTRA_CA_CERTS"] = str(certs / "ca.pem")
        else:
            command += [str(args.live_access_from.resolve(strict=True)), str(args.local_proxy_port)]
            env["OPI_CODEX_LIVE"] = "1"
        run = subprocess.run(command, cwd=REPO_ROOT, env=env, capture_output=True, timeout=300)
        issues = []
        raw = root / "trace.json"
        if run.stdout:
            trace = json.loads(run.stdout)
            write_json(raw, trace)
            if mode == "live":
                issues += live_issues(trace)
        if run.returncode:
            if mode == "fixture":
                (root / "stderr.log").write_bytes(run.stderr)
            issues.append(f"Observer exited {run.returncode}")
        elif not run.stdout:
            issues.append("Observer returned no trace")
        result["rounds"].append({"round": index, "exit": run.returncode,
                                 "trace_sha256": file_hash(raw) if raw.exists() else None, "issues": issues})
        print(f"Round {index}: {len(issues)} comparison failures", flush=True)
    require(file_hash(candidate), candidate_digest, "Rust release executable during replay")
    write_json(args.output / "report.json", result)
    return int(any(row["issues"] for row in result["rounds"]))


if __name__ == "__main__":
    raise SystemExit(main())
