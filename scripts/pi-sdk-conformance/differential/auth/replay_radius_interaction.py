"""Replay Radius login and refresh contracts with a pinned Pi 1.6.1 gateway peer."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import subprocess
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, REPO_ROOT, file_hash, runtime_environment
from auth.replay_get_auth import candidate
from auth.replay_radius_callback import DIST as CALLBACK_DIST, SOURCES as CALLBACK_SOURCES, TARGET
from lifecycle.replay_telemetry import require, verify_baseline


OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/auth/observe_radius_interaction.mjs"
UNITS = ("auth/oauth/trusted-url", "auth/oauth/device-code", "providers/radius-config", "index", "models",
         "auth/helpers", "auth/oauth/load", "auth/credential-store", "auth/resolve")
SOURCES = (CALLBACK_SOURCES + tuple(f"packages/ai/src/{name}.ts" for name in UNITS)
           + ("packages/ai/test/models-runtime.test.ts",))
DIST = CALLBACK_DIST + tuple(("ai", f"{name}.js") for name in UNITS)
TESTS = {
    "endpoint": ("interaction::radius_validates_and_normalizes_interactive_endpoints", "RADIUS_ENDPOINT_PAIR"),
    "expiry": ("interaction::radius_reuse_window_and_rotation_keep_service_expiry", "RADIUS_EXPIRY_PAIR"),
}


def read_observation(stdout, test, marker, pre_fix):
    require(stdout.count(f"test {test} ..."), 1, "exact named test")
    summary = (r"^test result: FAILED\. 0 passed; 1 failed; 0 ignored;" if pre_fix else
               r"^test result: ok\. 1 passed; 0 failed; 0 ignored;")
    require(len(re.findall(summary, stdout, re.M)), 1, "executed named test count")
    rows = re.findall(rf"{marker} ([^\r\n]+)", stdout)
    require(len(rows), 1, "one paired observation")
    return json.loads(rows[0])


def validate_endpoint_rows(rows, pre_fix):
    require([(row["mode"], row["case"]) for row in rows], [
        (mode, label) for mode in ("browser", "device-code")
        for label in ("non-http", "relative", "normalized")
    ], "endpoint cases")
    for row in rows:
        browser = row["mode"] == "browser"
        label = row["case"]
        valid = label == "normalized"
        expected = {"presented": valid, "normalized": valid,
                    "pkce_query": True if valid and browser else None}
        before = {"presented": True, "normalized": False,
                  "pkce_query": label == "non-http" if browser else None}
        require(row["pi"], expected, f"Pi {row['mode']} {label}")
        require(row["rust"], before if pre_fix else expected, f"Rust {row['mode']} {label}")
        require(row["wire"], [{"method": "GET" if browser else "POST",
                               "path": "/v1/oauth" if browser else "/v1/oauth/device",
                               "valid": True}], "only the initial gateway request")


def validate_expiry_rows(rows, pre_fix):
    cases = [
        ("reuse", 390, 900, None, ["issued", "issued"], "issued"),
        ("near-expiry", 330, 900, None, ["rotated", "rotated"], "rotated"),
        ("short-refresh", 330, 30, None, ["rotated"], "rotated"),
        ("explicit-minimum", 390, 430, 400, ["too-short"], "rotated"),
        ("expired-refresh", 120, -1, None, ["rotated"], "rotated"),
    ]
    require([row["case"] for row in rows], [case[0] for case in cases], "expiry cases")
    for row, (label, issued_ttl, refresh_ttl, minimum, outcomes, stored) in zip(rows, cases, strict=True):
        require((row["issued_ttl"], row["refresh_ttl"], row["minimum"]),
                (issued_ttl, refresh_ttl, minimum), f"{label} fixture lifetimes")
        rust_outcomes = ["expired"] if label == "expired-refresh" else outcomes
        rust_stored = stored
        if pre_fix:
            if label in ("near-expiry", "short-refresh"):
                rust_stored = "issued"
                rust_outcomes = ["issued"] * len(outcomes)
            elif label == "explicit-minimum":
                rust_outcomes = ["rotated"]
        for runtime, values, saved, expiry in (("pi", outcomes, stored, "margin"),
                                               ("rust", rust_outcomes, rust_stored, "service")):
            require(row[runtime], {"issued_expiry": expiry, "outcomes": values,
                                   "stored": saved, "stored_expiry": expiry}, f"{runtime} {label} result")
            wire = ["device-start", "device-exchange"]
            if saved == "rotated":
                wire.append("refresh")
            require(row[f"{runtime}_wire"], wire, f"{runtime} {label} actual gateway requests")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True)
    parser.add_argument("--cargo-log", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--case", choices=TESTS)
    parser.add_argument("--expect-pre-fix", action="store_true")
    args = parser.parse_args()
    if args.snapshot.name != "pi-1.6.1" or args.rounds < 1:
        parser.error("expected pi-1.6.1 and a positive round count")
    if args.expect_pre_fix and not args.case:
        parser.error("--expect-pre-fix requires one --case")
    snapshot = args.snapshot.resolve(strict=True)
    baseline = verify_baseline(snapshot, SOURCES, DIST)
    require(baseline["node"], "v24.13.0", "Node version")
    environment = runtime_environment()
    baseline["undici"] = subprocess.check_output(["node", "-p", "process.versions.undici"],
                                                 env=environment, text=True).strip()
    require(baseline["undici"], "7.18.2", "Node Undici")
    build = candidate(args.cargo_log, TARGET)
    output = args.output.resolve()
    output.mkdir()
    settings = {"OPI_PI_RADIUS_INTERACTION": str(snapshot)}
    selected = (args.case,) if args.case else tuple(TESTS)
    rounds = []
    for index in range(1, args.rounds + 1):
        observed = {}
        for case in selected:
            test, marker = TESTS[case]
            command = [build["test_executable"], "--exact", "--nocapture", "--test-threads=1", test]
            run = subprocess.run(command, cwd=REPO_ROOT, env=environment | settings,
                                 stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=30)
            log = output / f"round-{index}-{case}.log"
            log.write_bytes(run.stdout)
            require(run.returncode, 101 if args.expect_pre_fix else 0, f"test exit in {log}")
            trace = read_observation(run.stdout.decode("utf-8"), test, marker, args.expect_pre_fix)
            validate = validate_endpoint_rows if case == "endpoint" else validate_expiry_rows
            validate(trace, args.expect_pre_fix)
            if rounds:
                require(trace, rounds[0][case]["trace"], "repeated observations")
            observed[case] = {"command": command, "environment": settings, "named_tests": 1,
                              "exit": run.returncode, "log_sha256": file_hash(log), "trace": trace}
        rounds.append(observed)
        print(f"round {index}: {len(observed)} exact named test(s), cases {', '.join(observed)}", flush=True)
    require(candidate(args.cargo_log, TARGET), build, "immutable Rust candidate")
    report = {"baseline": baseline, "candidate": build, "observer_sha256": file_hash(OBSERVER),
              "runner_sha256": file_hash(Path(__file__)), "pre_fix": args.expect_pre_fix, "rounds": rounds}
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
