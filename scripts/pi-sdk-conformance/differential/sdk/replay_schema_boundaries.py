"""Compare Pi 1.6.1 and Rust release Schema calls on number and declaration boundaries."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import FIXTURE_DIR, REPO_ROOT, file_hash, run_json
from sdk.replay_schema_corpus import CONFORMANCE, FIXTURES, SCHEMA, SUITE, TOOLS, build_probe, read, write
from lifecycle.replay_telemetry import require, verify_baseline


DECLARATIONS = FIXTURE_DIR / "schema-boundaries.json"
STAGES = ("compile", "check", "errors", "coerce", "parse")
PI_STAGES = {
    "type-array-with-a-non-string": (False, "ok", "invalid"),
    "draft7-inactive-invalid-pattern": (True, "error", "error"),
    "malformed-property-declaration": None,
    "mixed-type-coerces-via-known-member": (False, "ok", "ok"),
    "mixed-type-diagnostic-order": (False, "ok", "invalid"),
    "draft7-invalid-pattern-empty-object": (True, "error", "error"),
    "draft7-invalid-pattern-scalar": (False, "ok", "invalid"),
    "draft7-ignore-string-pattern-during-property-coercion": (True, "ok", "ok"),
    "native-integer-identity": (True, "ok", "ok"),
}


def bignum_plan(snapshot: Path) -> list[dict]:
    cases = []
    for draft, directory in (("7", "draft7"), ("2020-12", "draft2020-12")):
        for direction, description in (("max", "maximum integer comparison"), ("min", "minimum integer comparison")):
            fixture = f"{FIXTURES}/{SUITE}/tests/{directory}/optional/bignum.json"
            path = snapshot / fixture
            group, = [index for index, item in enumerate(read(path)) if item["description"] == description]
            cases.append({
                "id": f"draft{draft}-bignum-{direction}", "draft": draft,
                "path": str(path), "fixture": fixture, "group": group, "item": 0,
            })
    return cases


def validate_stages(row: dict, expected: tuple | None) -> None:
    if expected is None:
        require(row["compile"]["kind"], "invalid_schema", row["id"])
        require([stage for stage in STAGES if stage in row], ["compile"], row["id"])
        return
    check, coerce, parse = expected
    require(row["compile"], {"status": "ok"}, row["id"])
    require(row["check"], {"status": "ok", "value": check}, row["id"])
    require(row["errors"]["value"] == [], check, row["id"])
    require(row["coerce"]["status"], coerce, row["id"])
    require(row["parse"]["status"], parse, row["id"])
    if parse == "error":
        for stage in ("coerce", "parse"):
            require(row[stage]["kind"], "regex", row["id"])
    if parse == "ok":
        require(row["parse"], row["coerce"], row["id"])


def normalize(stage: dict | None) -> dict | None:
    if stage is not None and stage["status"] == "error":
        return {key: stage[key] for key in ("status", "kind")}
    if stage is not None:
        return {key: value for key, value in stage.items() if key != "representation"}
    return None


def number_matches(row: dict, side: str, positive: bool) -> bool:
    rust_unsigned = side == "rust" and positive
    serialized = ("18446744073709551600" if rust_unsigned else "18446744073709552000") if positive else (
        "-1.8446744073709552e+19" if side == "rust" else "-18446744073709552000"
    )
    return row == {
        "status": "ok", "value": json.loads(serialized), "json": serialized,
        "number_bits": "43f0000000000000" if positive else "c3f0000000000000",
        "representation": "u64" if rust_unsigned else "binary64",
    }


def compare(plan: dict, pi: list[dict], rust: list[dict]) -> dict:
    numeric = {case["id"]: case["id"].endswith("-max") for case in plan["bignum"]}
    ids = list(numeric) + list(PI_STAGES)
    require([row["id"] for row in pi], ids, "Pi case order")
    require([row["id"] for row in rust], ids, "Rust case order")
    matches, retained, differences = [], [], []
    for left, right in zip(pi, rust, strict=True):
        id_ = left["id"]
        require(right["draft"], left["draft"], id_)
        require(left["draft"] in ("7", "2020-12"), True, id_)
        validate_stages(left, PI_STAGES.get(id_, (True, "ok", "ok")))
        fields = [stage for stage in STAGES if normalize(left.get(stage)) != normalize(right.get(stage))]
        if id_ in numeric:
            positive = numeric[id_]
            known = fields == ["coerce", "parse"] and all(
                number_matches(row[stage], side, positive)
                for side, row in (("pi", left), ("rust", right))
                for stage in ("coerce", "parse")
            )
            if known:
                retained.append({"id": id_, "fields": fields, "kind": "native-u64" if positive else "binary64-spelling"})
                continue
        elif id_ == "native-integer-identity":
            expected = [["", "const", "expected 18446744073709551615"]]
            known = (
                fields == ["check", "errors", "coerce", "parse"]
                and right["check"] == {"status": "ok", "value": False}
                and right["errors"] == {"status": "ok", "value": expected}
                and right["parse"] == {"status": "invalid", "diagnostics": expected}
                and number_matches(left["coerce"], "pi", True)
                and number_matches(right["coerce"], "rust", True)
            )
            if known:
                retained.append({"id": id_, "fields": fields, "kind": "exact-const-comparison"})
                continue
        elif not fields:
            if id_ == "malformed-property-declaration":
                fields = [] if right["compile"].get("path") == "/properties/invalid" else ["compile.path"]
            if id_ in ("draft7-inactive-invalid-pattern", "draft7-invalid-pattern-empty-object"):
                fields = [f"{stage}.path" for stage in ("coerce", "parse")
                          if right[stage].get("path") != "/patternProperties/["]
            if not fields:
                matches.append(id_)
                continue
        differences.append({"id": id_, "fields": fields, "pi": left, "rust": right})
    return {"matches": matches, "retained": retained, "differences": differences, "passed": not differences}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True, help="the verified Pi 1.6.1 source and npm install")
    parser.add_argument("--cargo-log", type=Path, required=True, help="artifact log for a Cargo release build")
    parser.add_argument("--output", type=Path, required=True, help="new directory for raw output and report")
    args = parser.parse_args()
    snapshot, output = args.snapshot.resolve(strict=True), args.output.resolve()
    plan = {"bignum": bignum_plan(snapshot), "declarations": str(DECLARATIONS)}
    sources = [f"{SCHEMA}/src/{name}.ts" for name in ("validator", "compiler", "checks", "explain", "coerce")]
    sources += [CONFORMANCE] + list(dict.fromkeys(case["fixture"] for case in plan["bignum"]))
    baseline = verify_baseline(snapshot, sources, [("schema", "index.js")])
    output.mkdir()
    manifest = output / "boundary-input.json"
    write(manifest, plan)
    build = build_probe(args.cargo_log.resolve(strict=True), output, source=TOOLS / "sdk/observe_schema_boundaries.rs",
                        release=True)
    commands = {
        **{f"pi-{round_}": ["node", "--experimental-import-meta-resolve",
                            str(TOOLS / "sdk/observe_schema_boundaries.mjs"), str(snapshot), str(manifest)]
           for round_ in range(1, 4)},
        "rust": [build["exe"], str(manifest)],
    }
    traces, observations = {}, {}
    for name, command in commands.items():
        observed = run_json(command, REPO_ROOT)
        traces[name] = observed.pop("trace")
        (output / f"{name}.json").write_bytes(observed.pop("stdout").encode("utf-8"))
        observations[name] = observed
    for name in ("pi-2", "pi-3"):
        require(observations[name]["stdout_sha256"], observations["pi-1"]["stdout_sha256"], "repeatable Pi trace")
    result = compare(plan, traces["pi-1"], traces["rust"])
    write(output / "report.json", {
        "baseline": baseline, "inputs": {"manifest_sha256": file_hash(manifest), "declarations_sha256": file_hash(DECLARATIONS)},
        "candidate": build, "observations": observations, **result,
    })
    print(json.dumps({key: len(result[key]) for key in ("matches", "retained", "differences")} | {"passed": result["passed"]}))
    return 0 if result["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
