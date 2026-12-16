"""Replay overlapping Radius refreshes and legacy catalog import on Pi 1.6.1."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, REPO_ROOT, file_hash, runtime_environment
from auth.replay_get_auth import candidate
from auth.replay_radius_catalog_auth import DIST, SOURCES, TARGET
from auth.replay_radius_interaction import read_observation
from lifecycle.replay_telemetry import require, verify_baseline

OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/auth/observe_radius_catalog_lifecycle.mjs"
TESTS = {
    "overlap": ("radius_catalog_cancellation_and_overlapping_refreshes", "RADIUS_CATALOG_OVERLAP_PAIR"),
    "legacy": ("radius_imports_legacy_oauth_catalog_before_network_refresh", "RADIUS_CATALOG_LEGACY_PAIR"),
}


def checkpoint(credential, saved):
    return {"credential": credential, "saved": saved}


def catalog(credential, saved):
    return {"request": "catalog", **checkpoint(credential, saved), "bearer": credential, "valid": True}


def validate_overlap(rows):
    cases = ("cancel-response", "replace-rotation", "parallel-rotation", "late-catalog")
    require([row["case"] for row in rows], list(cases), "overlap cases")
    seed = ["seed"]
    for row, case in zip(rows, cases, strict=True):
        parallel = case == "parallel-rotation"
        late = case == "late-catalog"
        wire = [{"request": "refresh", **checkpoint("issued", seed), "valid": True}]
        wire += [catalog("rotated", seed)] * (2 if parallel or late else 1)
        for runtime in ("pi", "rust"):
            pi = runtime == "pi"
            settled = "completed" if pi else "published"
            before = checkpoint("rotated", ["newer"]) if late else checkpoint("issued", seed)
            final = ["stale" if pi else "newer"] if late else ["fresh"]
            older = ("cancelled" if case == "cancel-response" or (case == "replace-rotation" and not pi)
                     else "superseded" if late and not pi else settled)
            newer = "superseded" if parallel and not pi else settled
            require(row[runtime], {
                "wire": wire,
                "observed": {"outcomes": [older, newer], "checkpoint": before,
                             "final": checkpoint("rotated", final), "restored": final},
            }, f"{runtime} {case}")


def validate_legacy(rows, pre_fix=False):
    cases = ("legacy-missing-cache", "legacy-empty-cache", "legacy-invalid-rows", "legacy-wrong-origin")
    require([row["case"] for row in rows], list(cases), "legacy catalog cases")
    for row, case in zip(rows, cases, strict=True):
        for runtime in ("pi", "rust"):
            imported, base, saved, wire = None, None, None, []
            if case == "legacy-missing-cache":
                if runtime == "pi" or not pre_fix:
                    imported, base = ["legacy"], "GATEWAY/legacy/v1"
                saved, wire = ["fresh"], [catalog("issued", imported)]
            elif case == "legacy-empty-cache":
                imported = saved = []
            elif case == "legacy-wrong-origin" and runtime == "pi":
                imported = saved = ["legacy"]
                base = "https://untrusted.invalid/legacy"
            require(row[runtime], {
                "observed": {"after_import": imported, "base": base, "saved": saved,
                             "live": saved or [], "credential_unchanged": True},
                "wire": wire,
            }, f"{runtime} {case}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--cargo-log", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--case", choices=TESTS)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--expect-pre-fix", action="store_true")
    args = parser.parse_args()
    if args.snapshot.name != "pi-1.6.1" or args.rounds < 1:
        parser.error("expected pi-1.6.1 and a positive round count")
    if args.expect_pre_fix and args.case != "legacy":
        parser.error("--expect-pre-fix requires --case legacy")

    baseline = verify_baseline(args.snapshot.resolve(strict=True), SOURCES, DIST)
    require(baseline["node"], "v24.13.0", "Node version")
    env = runtime_environment()
    baseline["undici"] = subprocess.check_output(["node", "-p", "process.versions.undici"],
                                               env=env, text=True).strip()
    require(baseline["undici"], "7.18.2", "Node Undici")
    build = candidate(args.cargo_log, TARGET)
    output = args.output.resolve()
    output.mkdir()
    settings = {"OPI_PI_RADIUS_CATALOG_AUTH": str(args.snapshot.resolve())}
    selected = (args.case,) if args.case else tuple(TESTS)
    rounds = []
    for index in range(1, args.rounds + 1):
        traces = {}
        for case in selected:
            name, marker = TESTS[case]
            test = f"catalog_auth::lifecycle::{name}"
            command = [build["test_executable"], "--exact", "--nocapture", "--test-threads=1", test]
            run = subprocess.run(command, cwd=REPO_ROOT, env=env | settings,
                                 stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=85)
            log = output / f"round-{index}-{case}.log"
            log.write_bytes(run.stdout)
            require(run.returncode, 101 if args.expect_pre_fix else 0, f"test exit in {log}")
            rows = read_observation(run.stdout.decode("utf-8"), test, marker, args.expect_pre_fix)
            if case == "overlap":
                validate_overlap(rows)
            else:
                validate_legacy(rows, args.expect_pre_fix)
            if rounds:
                require(rows, rounds[0][case]["trace"], "reproducible observations")
            traces[case] = {
                "command": command, "environment": settings, "named_tests": 1,
                "exit": run.returncode, "log_sha256": file_hash(log), "trace": rows,
                "gateway_requests": {runtime: sum(len(row[runtime]["wire"]) for row in rows)
                                     for runtime in ("pi", "rust")},
            }
        rounds.append(traces)
        print(f"round {index}: {len(traces)} exact named test(s), cases {', '.join(traces)}", flush=True)
    require(candidate(args.cargo_log, TARGET), build, "immutable Rust candidate")
    report = {"baseline": baseline, "candidate": build, "observer_sha256": file_hash(OBSERVER),
              "runner_sha256": file_hash(Path(__file__)), "pre_fix": args.expect_pre_fix, "rounds": rounds}
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
