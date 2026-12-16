"""Replay Radius catalog credential resolution against the pinned Pi 1.6.1 release."""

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
from auth.replay_radius_interaction import DIST as OAUTH_DIST, SOURCES as OAUTH_SOURCES, read_observation
from lifecycle.replay_telemetry import require, verify_baseline


TARGET = "radius_builtin_catalog"
OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/auth/observe_radius_catalog_auth.mjs"
SOURCES = OAUTH_SOURCES + ("packages/ai/src/models-store.ts", "packages/ai/test/radius-provider.test.ts")
DIST = OAUTH_DIST + (("ai", "models-store.js"),)
TESTS = {
    "threshold": ("catalog_auth::radius_catalog_reuses_until_the_gateway_margin", "RADIUS_CATALOG_THRESHOLD_PAIR"),
    "commit": (
        "catalog_auth::radius_catalog_waits_for_commit_and_preserves_cancelled_or_failed_refreshes",
        "RADIUS_CATALOG_COMMIT_PAIR",
    ),
}

EXCHANGE = {"request": "refresh", "durable": "issued", "valid": True}


def catalog(credential):
    return {"request": "catalog", "bearer": credential, "durable": credential, "valid": True}


def expected(outcome, credential, models, wire, *, saved=None, reads=True, held=False):
    return {
        "observed": {"outcome": outcome, "cred": credential, "catalog": models,
                     "saved_catalog": saved if saved is not None else models,
                     "read_credential": reads, "held_commit": held},
        "wire": wire,
    }


def validate_threshold(rows, pre_fix):
    cases = [
        ("fresh", False),
        ("inside-chat-window", False),
        ("inside-radius-margin", True),
        ("expired", True),
    ]
    require([row["case"] for row in rows], [name for name, _ in cases], "credential threshold cases")
    for row, (name, rotate) in zip(rows, cases, strict=True):
        for runtime in ("pi", "rust"):
            rotated = rotate or (pre_fix and runtime == "rust" and name == "inside-chat-window")
            credential = "rotated" if rotated else "issued"
            wire = ([EXCHANGE] if rotated else []) + [catalog(credential)]
            require(row[runtime], expected("published", credential, ["fresh"], wire), f"{runtime} {name}")


def validate_commit(rows):
    rotate_only = [EXCHANGE]
    rotate_and_fetch = [EXCHANGE, catalog("rotated")]
    seed, fresh = ["seed"], ["fresh"]
    outcomes = {
        "held-commit": expected("published", "rotated", fresh, rotate_and_fetch, held=True),
        "cancel-before-entry": expected("cancelled", "issued", [], [], saved=seed, reads=False),
        "cancel-pending-commit": expected("cancelled", "rotated", seed, rotate_only, held=True),
        "exchange-failed": expected("exchange-error", "issued", seed, rotate_only),
        "write-failed": expected("write-error", "issued", seed, rotate_only),
        "catalog-failed": expected("catalog-error", "rotated", seed, rotate_and_fetch),
        "short-rotation": expected("published", "rotated", fresh, rotate_and_fetch),
        "expired-rotation": expected("expired-access", "rotated", seed, rotate_only),
        "offline-restore": expected("offline", "issued", seed, [], reads=False),
    }
    require([row["case"] for row in rows], list(outcomes), "credential commit cases")
    for row in rows:
        name = row["case"]
        require(row["rust"], outcomes[name], f"Rust {name}")
        pi = {
            "expired-rotation": expected("published", "rotated", fresh, rotate_and_fetch),
            "offline-restore": expected("offline", "issued", seed, []),
        }.get(name, outcomes[name])
        require(row["pi"], pi, f"Pi {name}")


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
    if args.expect_pre_fix and args.case != "threshold":
        parser.error("--expect-pre-fix requires --case threshold")

    snapshot = args.snapshot.resolve(strict=True)
    baseline = verify_baseline(snapshot, SOURCES, DIST)
    require(baseline["node"], "v24.13.0", "Node version")
    environment = runtime_environment()
    baseline["undici"] = subprocess.check_output(
        ["node", "-p", "process.versions.undici"], env=environment, text=True,
    ).strip()
    require(baseline["undici"], "7.18.2", "Node Undici")
    build = candidate(args.cargo_log, TARGET)
    output = args.output.resolve()
    output.mkdir()
    settings = {"OPI_PI_RADIUS_CATALOG_AUTH": str(snapshot)}
    selected = (args.case,) if args.case else tuple(TESTS)
    rounds = []
    for index in range(1, args.rounds + 1):
        traces = {}
        for case in selected:
            test, marker = TESTS[case]
            command = [build["test_executable"], "--exact", "--nocapture", "--test-threads=1", test]
            run = subprocess.run(
                command, cwd=REPO_ROOT, env=environment | settings,
                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=55,
            )
            log = output / f"round-{index}-{case}.log"
            log.write_bytes(run.stdout)
            require(run.returncode, 101 if args.expect_pre_fix else 0, f"test exit in {log}")
            trace = read_observation(run.stdout.decode("utf-8"), test, marker, args.expect_pre_fix)
            if case == "threshold":
                validate_threshold(trace, args.expect_pre_fix)
            else:
                validate_commit(trace)
            if rounds:
                require(trace, rounds[0][case]["trace"], "repeated observations")
            traces[case] = {"command": command, "environment": settings, "named_tests": 1,
                            "exit": run.returncode, "log_sha256": file_hash(log), "trace": trace}
        rounds.append(traces)
        print(f"round {index}: {len(traces)} exact named test(s), cases {', '.join(traces)}", flush=True)
    require(candidate(args.cargo_log, TARGET), build, "immutable Rust candidate")
    report = {"baseline": baseline, "candidate": build, "observer_sha256": file_hash(OBSERVER),
              "runner_sha256": file_hash(Path(__file__)), "pre_fix": args.expect_pre_fix, "rounds": rounds}
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
