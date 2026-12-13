"""Compare public Schema calls against the complete, frozen Pi 1.6.1 Draft 7 and 2020-12 suite."""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import tarfile
from collections import Counter
from pathlib import Path

from common import DIFFERENTIAL_PATH, REPO_ROOT, file_hash, run_json, runtime_environment
from replay_telemetry import verify_baseline


SCHEMA = "packages/schema"
FIXTURES = f"{SCHEMA}/test/fixtures"
SUITE = "json-schema-test-suite"
CONFORMANCE = f"{SCHEMA}/test/conformance.test.ts"
TOOLS = REPO_ROOT / DIFFERENTIAL_PATH / "tools"
CONTROLS = REPO_ROOT / DIFFERENTIAL_PATH / "fixtures/schema-draft-controls.json"
PRECISION_CASES = {
    (draft, f"{SUITE}/tests/{directory}/optional/bignum.json", case)
    for draft, directory in (("7", "draft7"), ("2020-12", "draft2020-12"))
    for case in ("comparison works for high numbers", "comparison works for very negative numbers")
}


def read(path: Path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def write(path: Path, data) -> None:
    path.write_text(json.dumps(data, ensure_ascii=True, indent=2) + "\n", encoding="utf-8", newline="\n")


def corpus_plan(snapshot: Path) -> dict:
    root = snapshot / FIXTURES
    remote = root / SUITE / "remotes"
    registry = {
        f"http://localhost:1234/{path.relative_to(remote).as_posix()}": path.relative_to(root).as_posix()
        for path in sorted(remote.rglob("*.json"), key=Path.as_posix)
    }
    registry["http://json-schema.org/draft-07/schema"] = "meta-schemas/draft-07-schema.json"
    registry["https://json-schema.org/draft/2020-12/schema"] = "meta-schemas/draft2020-12-schema.json"
    for name in ("core", "applicator", "unevaluated", "validation", "meta-data", "format-annotation", "content"):
        registry[f"https://json-schema.org/draft/2020-12/meta/{name}"] = (
            f"meta-schemas/draft2020-12-meta-{name}.json"
        )
    tests = [
        {"draft": draft, "path": path.relative_to(root).as_posix()}
        for directory, draft in (("draft2020-12", "2020-12"), ("draft7", "7"))
        for path in sorted((root / SUITE / "tests" / directory).rglob("*.json"), key=Path.as_posix)
    ]
    paths = {case["path"] for case in tests} | set(registry.values())
    prefix = f"pi-1.6.1/{FIXTURES}/"
    dirs = (f"{SUITE}/tests/draft2020-12/", f"{SUITE}/tests/draft7/", f"{SUITE}/remotes/", "meta-schemas/")
    seen = set()
    with tarfile.open(snapshot.parent / "pi-1.6.1-source.tar.gz", "r|gz") as archive:
        for member in archive:
            if not member.isfile() or not member.name.startswith(prefix):
                continue
            relative = member.name.removeprefix(prefix)
            if not (relative.startswith(dirs) and relative.endswith(".json")):
                continue
            with archive.extractfile(member) as archived:
                expected = archived.read()
            for fixture_root in (root, REPO_ROOT / ".pi/pi-1.6.1" / FIXTURES):
                if (fixture_root / relative).read_bytes() != expected:
                    raise ValueError(f"fixture changed: {fixture_root / relative}")
            seen.add(relative)
    if paths != seen:
        raise ValueError(f"fixture inventory changed: {sorted(paths ^ seen)}")
    return {"registry": registry, "tests": tests, "sha256": {path: file_hash(root / path) for path in sorted(paths)}}


def build_probe(
    log: Path, output: Path, *, source: Path = TOOLS / "observe_schema_corpus.rs", release: bool = False,
    externs: frozenset[str] = frozenset({"opi_ai", "serde_json"}), stem: str = "observe-schema",
    cargo_native_links: bool = False,
) -> dict:
    candidates = {}
    native_links = set()
    for line in log.read_text(encoding="utf-8-sig").splitlines():
        if cargo_native_links and line.startswith('{"reason":"build-script-executed"'):
            native_links.update(path for path in json.loads(line)["linked_paths"] if path.startswith("native="))
        if not line.startswith('{"reason":"compiler-artifact"'):
            continue
        row = json.loads(line)
        name = row["target"]["name"]
        if name not in externs:
            continue
        for filename in row["filenames"]:
            if filename.endswith(".rlib"):
                if name in candidates and candidates[name]["path"] != filename:
                    raise ValueError(f"select a Cargo log with one {name} lib")
                candidates[name] = {
                    "path": filename, "features": row["features"], "package": row["package_id"],
                    "profile": row["profile"],
                }
    if candidates.keys() != externs:
        raise ValueError(f"missing Cargo-reported libraries: {sorted(externs - candidates.keys())}")
    if release and any(
        row["profile"]["opt_level"] != "3" or row["profile"]["test"]
        for row in candidates.values()
    ):
        raise ValueError("the boundary probe requires Cargo release libraries (opt-level 3)")
    executable = output / (stem + (".exe" if os.name == "nt" else ""))
    dependency_dirs = sorted({Path(row["path"]).parent for row in candidates.values()}, key=str)
    command = ["rustc", "--edition=2024", str(source), "-o", str(executable)]
    for directory in dependency_dirs:
        command.extend(["-L", f"dependency={directory}"])
    for native in sorted(native_links):
        command.extend(["-L", native])
    if release:
        command.extend(["-C", "opt-level=3"])
    for name, row in candidates.items():
        command.extend(["--extern", f"{name}={row['path']}"])
        row["sha256"] = file_hash(Path(row["path"]))
    env = runtime_environment()
    if os.name == "nt":
        env.update(TMP=str(output), TEMP=str(output))
    subprocess.run(command, env=env, check=True)
    return {
        "command": command, "exe": str(executable), "sha256": file_hash(executable),
        "cargo_log": str(log), "cargo_log_sha256": file_hash(log), "libraries": candidates,
        "toolchain": subprocess.check_output(["rustc", "-vV"], text=True).splitlines(),
        "lock_sha256": file_hash(REPO_ROOT / "Cargo.lock"),
    }


def equal_json(left, right) -> bool:
    if isinstance(left, bool) or isinstance(right, bool):
        return type(left) is type(right) and left == right
    if isinstance(left, list) and isinstance(right, list):
        return len(left) == len(right) and all(equal_json(a, b) for a, b in zip(left, right))
    if isinstance(left, dict) and isinstance(right, dict):
        return left.keys() == right.keys() and all(equal_json(left[key], right[key]) for key in left)
    return left == right


def compare(snapshot: Path, plan: dict, pi: list, rust: list) -> dict:
    drafts: dict[str, Counter] = {}
    files = {}
    differences, official_failures, ids, precision = [], [], [], set()
    conformance = (snapshot / CONFORMANCE).read_text(encoding="utf-8")
    expected_failures = set(re.findall(r'^\s*"(draft[^"]+ > [^"]+ > [^"]+)",\s*$', conformance, re.M))
    for file in plan["tests"]:
        draft, path = file["draft"], file["path"]
        counts = drafts.setdefault(draft, Counter())
        counts["files"] += 1
        files[path] = 0
        for group_index, group in enumerate(read(snapshot / FIXTURES / path)):
            counts["groups"] += 1
            for item, test in enumerate(group["tests"]):
                counts["cases"] += 1
                files[path] += 1
                case_id = [path, group_index, item]
                case_index = len(ids)
                ids.append(case_id)
                pi_row, rust_row = pi[case_index], rust[case_index]
                if pi_row["id"] != case_id or rust_row["id"] != case_id:
                    raise ValueError(f"lost or reordered case {case_id}")
                for row in (pi_row, rust_row):
                    if not isinstance(row["check"], bool) or row["check"] != (not row["errors"]):
                        raise ValueError(f"check and diagnostic verdict disagree for {case_id}")
                name = {
                    "draft": draft, "file": path,
                    "group": group["description"], "case": test["description"],
                }
                keys = ("check", "errors", "normalized", "parse")
                fields = [key for key in keys if not equal_json(pi_row[key], rust_row[key])]
                counts.update(fields)
                if fields:
                    precision_case = (draft, path, test["description"])
                    original = test["data"]
                    normalized = rust_row["normalized"]
                    retained = (
                        type(normalized) is int and normalized == original if isinstance(original, int) and original >= 0
                        else type(normalized) is float and isinstance(original, int) and normalized == float(original)
                    )
                    known = (
                        fields == ["normalized"] and precision_case in PRECISION_CASES
                        and retained and float(pi_row["normalized"]) == float(original)
                    )
                    if known:
                        precision.add(precision_case)
                    differences.append(name | {
                        "fields": fields, "retained_number_representation": known,
                        "pi": {field: pi_row[field] for field in fields},
                        "rust": {field: rust_row[field] for field in fields},
                    })
                if pi_row["check"] != test["valid"] or rust_row["check"] != test["valid"]:
                    official_name = " > ".join((
                        path.removeprefix(f"{SUITE}/tests/").removesuffix(".json"),
                        name["group"], name["case"],
                    ))
                    official_failures.append(name | {
                        "key": official_name, "id": case_id, "valid": test["valid"],
                        "instance": test["data"], "pi": pi_row["check"], "rust": rust_row["check"],
                        "pi_errors": pi_row["errors"], "rust_errors": rust_row["errors"],
                    })
    if len(ids) != len(pi) or len(ids) != len(rust):
        raise ValueError(f"expected {len(ids)} rows, observed {len(pi)} and {len(rust)}")
    known = {row["key"] for row in official_failures if row["pi"] == row["rust"]}
    return {
        "drafts": drafts, "files": files, "differences": differences, "official_failures": official_failures,
        "passed": known == expected_failures and len(official_failures) == len(expected_failures)
        and all(row["retained_number_representation"] for row in differences)
        and precision == PRECISION_CASES,
    }


def compare_controls(snapshot: Path, plan: dict, pi: list, rust: list) -> dict:
    rows, failures = [], []
    for file in plan["tests"]:
        path = file["path"]
        groups = file["groups"] if "groups" in file else read(snapshot / FIXTURES / path)
        for group_index, group in enumerate(groups):
            for item, test in enumerate(group["tests"]):
                case_id = [path, group_index, item]
                index = len(rows)
                if index >= min(len(pi), len(rust)) or pi[index]["id"] != case_id or rust[index]["id"] != case_id:
                    raise ValueError(f"missing or reordered draft control {case_id}")
                pi_row, rust_row = pi[index], rust[index]
                expected = {
                    "check": test["valid"],
                    "normalized": test.get("normalized", test["data"]),
                    "parse_ok": test.get("parse_ok", test["valid"]),
                }
                row = {
                    "id": case_id, "draft": file.get("draft", "default"), "formats": file.get("formats", False),
                    "group": group["description"], "case": test["description"], "expected": expected,
                    "pi": pi_row, "rust": rust_row,
                }
                rows.append(row)
                if not equal_json(pi_row, rust_row) or any(
                    not equal_json(observed["check"], expected["check"])
                    or not equal_json(observed["normalized"], expected["normalized"])
                    or (not observed["errors"]) != expected["check"]
                    or (not observed["parse"]) != expected["parse_ok"]
                    for observed in (pi_row, rust_row)
                ):
                    failures.append(case_id)
    if len(rows) != len(pi) or len(rows) != len(rust):
        raise ValueError(f"expected {len(rows)} draft controls, observed {len(pi)} and {len(rust)}")
    return {"cases": rows, "failures": failures, "passed": not failures}


def observe(snapshot: Path, manifest: Path, build: dict, output: Path, prefix: str = "") -> tuple:
    pi = run_json([
        "node", "--experimental-import-meta-resolve", str(TOOLS / "observe_schema_corpus.mjs"),
        str(snapshot), str(manifest),
    ], REPO_ROOT)
    rust = run_json([build["exe"], str(snapshot), str(manifest)], REPO_ROOT)
    observations = {}
    for name, observed in (("pi", pi), ("rust", rust)):
        (output / f"{prefix}{name}.json").write_bytes(observed["stdout"].encode("utf-8"))
        observations[name] = {key: observed[key] for key in ("command", "exit_code", "stdout_sha256", "stderr")}
    return pi["trace"], rust["trace"], observations


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True, help="installed Pi oracle's pi-1.6.1 source directory")
    parser.add_argument("--cargo-log", type=Path, required=True, help="cache-wrapper log with one opi-ai feature profile")
    parser.add_argument("--release", action="store_true", help="require Cargo release libraries")
    parser.add_argument("--draft-controls", action="store_true", help="also compare dialect options and annotation scope")
    parser.add_argument("--output", type=Path, required=True, help="new external result directory")
    args = parser.parse_args()
    snapshot, output = args.snapshot.resolve(strict=True), args.output.resolve()
    output.mkdir()
    sources = [f"{SCHEMA}/src/{name}.ts" for name in (
        "resolver", "compiler", "explain", "coerce", "checks", "validator", "annotations", "types", "index",
    )]
    sources += [f"{SCHEMA}/test/suite.ts", CONFORMANCE]
    baseline = verify_baseline(snapshot, sources, [("schema", "index.js"), ("schema", "formats/index.js")])
    plan = corpus_plan(snapshot)
    plan_file = output / "corpus.json"
    write(plan_file, plan)
    build = build_probe(args.cargo_log.resolve(strict=True), output, release=args.release)
    pi, rust, observations = observe(snapshot, plan_file, build, output)
    result = compare(snapshot, plan, pi, rust)
    report = {
        "baseline": baseline, "corpus_sha256": file_hash(plan_file), "candidate": build,
        "observations": observations, **result,
    }
    summary = {"drafts": result["drafts"]}
    if args.draft_controls:
        controls = read(CONTROLS) | {"registry": plan["registry"]}
        controls_file = output / "draft-controls.json"
        write(controls_file, controls)
        pi, rust, observations = observe(snapshot, controls_file, build, output, "controls-")
        evaluated = compare_controls(snapshot, controls, pi, rust)
        report["draft_controls"] = {
            "fixture_sha256": file_hash(CONTROLS), "plan_sha256": file_hash(controls_file),
            "observations": observations, **evaluated,
        }
        report["passed"] = report["passed"] and evaluated["passed"]
        summary["draft_controls"] = {"cases": len(evaluated["cases"]), "failures": evaluated["failures"]}
    write(output / "report.json", report)
    print(json.dumps(summary | {"passed": report["passed"]}))
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
