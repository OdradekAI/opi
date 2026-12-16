"""Replay Pi 1.6.1 public schema types and JavaScript host values against Rust release."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import shutil
import subprocess
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import FIXTURE_DIR, REPO_ROOT, file_hash, run_json, runtime_environment
from sdk.replay_schema_corpus import SCHEMA, TOOLS, build_probe, equal_json, read, write
from lifecycle.replay_telemetry import require, verify_baseline


FIXTURE = FIXTURE_DIR / "schema-static-host.json"
UNDEFINED = object()


def project(value):
    """Expected JSON projection of the fixture's explicitly tagged host values."""
    if isinstance(value, list):
        return [None if (item := project(entry)) is UNDEFINED else item for entry in value]
    if isinstance(value, dict):
        if "$bigint" in value:
            raise TypeError("JSON has no bigint")
        if "$undefined" in value:
            return UNDEFINED
        for tag in ("$bytes", "$clamped"):
            if tag in value:
                return {str(index): item for index, item in enumerate(value[tag])}
        return {key: item for key, entry in value.items() if (item := project(entry)) is not UNDEFINED}
    return value


def serialization(value):
    try:
        projected = project(value)
    except TypeError:
        return {"throws": "TypeError"}
    if projected is UNDEFINED:
        return {"undefined": True}
    return {"text": json.dumps(projected, ensure_ascii=False, separators=(",", ":"))}


def observe_value(value):
    return {"value": value, "serialization": serialization(value)}


def check_pi_observation(id_, sample, row):
    incoming = sample["js"] if "js" in sample else sample["json"]
    require(row["input"], observe_value(incoming), f"{id_}: input and serialization")
    if "js_check" in sample:
        require(row["check"], sample["js_check"], f"{id_}: strict check")
        converted = sample.get("pi_coerced", incoming)
        require(row["converted"], observe_value(converted), f"{id_}: host conversion")
    if "pi_coerced" in sample:
        require(row["converted"], observe_value(sample["pi_coerced"]), f"{id_}: conversion")
        require(row["parsed"].get("ok"), sample.get("pi_parse_ok", True), f"{id_}: parsed conversion")
    if isinstance(row["errors"], list):
        require(row["check"], not row["errors"], f"{id_}: strict diagnostics")
    if row["parsed"].get("ok"):
        require(row["parsed"]["output"], row["converted"], f"{id_}: parsed result")


def compare(fixture, pi, rust):
    require(pi["runtime"], {
        "static_exported": False, "unsafe_default": {"text": "{}"}, "unsafe_default_accepts_null": True,
    }, "Pi type-only Static and default unsafe")
    require(rust["runtime"], {
        "typed_integers": ["42", "18446744073709551615"], "too_wide_for_vec_u8": True,
        "undefined_token_is_invalid_json": True, "bigint_suffix_is_invalid_json": True,
        "missing_from_get": True, "null_from_get": True,
    }, "Rust's second typed deserialization and JSON boundary")
    pi_groups, rust_groups = pi["groups"], rust["groups"]
    json_groups = [id_ for id_, group in fixture.items() if "schema" in group]
    require(list(pi_groups), list(fixture), "Pi declarations")
    require(list(rust_groups), json_groups, "Rust declarations")
    counts = {"declarations": len(fixture), "inputs": 0, "paired_inputs": 0, "matching_inputs": 0}
    differences, retained = [], []
    for id_, group in fixture.items():
        left = pi_groups[id_]
        expected_schema = group.get("schema", group.get("js_schema"))
        require(left["schema_json"], serialization(expected_schema), id_)
        require(list(left["rows"]), list(group["inputs"]), f"{id_}: Pi inputs")
        if id_ in rust_groups:
            right = rust_groups[id_]
            require(right["schema_json"], serialization(expected_schema), id_)
            require(list(right["rows"]), [key for key, item in group["inputs"].items() if "json" in item], id_)
        else:
            retained.append({"id": id_, "kind": "host-declaration"})
        for name, sample in group["inputs"].items():
            case_id = f"{id_}/{name}"
            counts["inputs"] += 1
            pi_row = left["rows"][name]
            check_pi_observation(case_id, sample, pi_row)
            if id_ not in rust_groups or "js" in sample:
                retained.append({
                    "id": case_id, "kind": "host-declaration-input" if id_ not in rust_groups else "host-input",
                })
                continue
            rust_row = right["rows"][name]
            counts["paired_inputs"] += 1
            if "pi_coerced" in sample:
                require(rust_row["converted"], observe_value(sample.get("rust_coerced", sample["json"])), case_id)
                if sample.get("rust_parse_ok"):
                    require(rust_row["parsed"], {"ok": True, "output": rust_row["converted"]}, case_id)
                else:
                    require(rust_row["parsed"], {
                        "ok": False, "errors": sample.get("rust_parse_errors", rust_row["errors"]),
                    }, case_id)
                if any(not equal_json(pi_row[key], rust_row[key]) for key in ("input", "check", "errors")):
                    differences.append({"id": case_id, "pi": pi_row, "rust": rust_row})
                else:
                    retained.append({"id": case_id, "kind": "host-conversion"})
            elif equal_json(pi_row, rust_row):
                counts["matching_inputs"] += 1
            else:
                differences.append({"id": case_id, "pi": pi_row, "rust": rust_row})

    def row(group, name):
        return pi_groups[group]["rows"][name]

    require(row("bigint-bounds", "below")["errors"], [
        ["", "minimum", "expected >= 2"], ["", "exclusiveMinimum", "expected > 2"],
        ["", "multipleOf", "expected a multiple of 2"],
    ], "ordered bigint diagnostics below minimum")
    require(row("bigint-bounds", "converted-outside")["parsed"], {"ok": False, "errors": [
        ["", "maximum", "expected <= 10"], ["", "exclusiveMaximum", "expected < 10"],
        ["", "multipleOf", "expected a multiple of 2"],
    ]}, "validation after bigint conversion")
    require(row("bigint-literal", "diagnostic-throws")["errors"], {"throws": "TypeError"}, "bigint literal diagnostics")
    require(row("bigint-literal", "diagnostic-throws")["parsed"], {"throws": "TypeError"}, "bigint literal parse failure")
    literal = row("bigint-literal", "conversion-before-diagnostic")
    require(literal["errors"], {"throws": "TypeError"}, "bigint literal strict error reporting")
    require(literal["parsed"], {"ok": True, "output": literal["converted"]}, "bigint literal accepts converted input")
    require(row("bytes", "host-empty")["errors"], [["", "minLength", "expected at least 1 bytes"]], "bytes minimum")
    require(row("bytes", "host-over")["errors"], [["", "maxLength", "expected at most 2 bytes"]], "bytes maximum")
    require(row("undefined-object", "missing")["errors"], [["/given", "required", "missing"]], "omitted required property")
    require(row("undefined-object", "required-invalid")["errors"], [["/amount", "required", "missing"]], "undefined amount")
    require(row("undefined-array", "mixed-invalid")["parsed"], {
        "ok": False, "errors": [["/1", "type", "expected undefined, got integer"]],
    }, "invalid array sibling after undefined conversion")
    return {"counts": counts, "retained": retained, "differences": differences, "passed": not differences}


def run_compiler(command, output, name, directory):
    result = subprocess.run(command, cwd=directory, env=runtime_environment(), capture_output=True, timeout=60)
    for stream in ("stdout", "stderr"):
        (output / f"{name}.{stream}").write_bytes(getattr(result, stream))
    return {
        "command": command, "exit_code": result.returncode,
        "stdout_sha256": hashlib.sha256(result.stdout).hexdigest(),
        "stderr_sha256": hashlib.sha256(result.stderr).hexdigest(),
    }, result.stdout.decode("utf-8"), result.stderr.decode("utf-8")


def diagnostic_markers(contents, marker):
    return [
        (line + 1, match[1])
        for line, text in enumerate(contents.splitlines(), start=1)
        if (match := re.search(marker, text))
    ]


def declarations_digest(directory):
    paths = sorted((*directory.rglob("*.d.ts"), *directory.rglob("*.d.mts")), key=Path.as_posix)
    require(bool(paths), True, f"declarations in {directory}")
    manifest = [f"{path.relative_to(directory).as_posix()} {file_hash(path)}\n" for path in paths]
    return hashlib.sha256("".join(manifest).encode("utf-8")).hexdigest()


def compile_types(snapshot, tsc, typebox, output, build):
    stage = output / "type-consumer"
    packages = stage / "node_modules"
    schema = snapshot.parent / "node_modules/@earendil-works/pi-schema"
    runtime_typebox = snapshot / "node_modules/typebox"
    lock = read(snapshot / "package-lock.json")["packages"]
    pin = lock["node_modules/typebox"]
    require(read(typebox / "package.json")["version"], pin["version"], "TypeBox version")
    for entry in ("package.json", "build/index.mjs"):
        require(file_hash(typebox / entry), file_hash(runtime_typebox / entry), f"TypeBox {entry}")
    for source, install in ((schema, packages / "@earendil-works/pi-schema"), (typebox, packages / "typebox")):
        shutil.copytree(source, install, ignore=shutil.ignore_patterns("*.map"))
    positive = TOOLS / "sdk/schema_static_types.mts"
    negative = "schema_static_types_unmasked.mts"
    shutil.copyfile(positive, stage / positive.name)
    source = positive.read_text(encoding="utf-8")
    (stage / negative).write_text(source.replace("@ts-expect-error", "expected diagnostic"), encoding="utf-8")
    version, stdout, stderr = run_compiler([str(tsc), "--version"], output, "ts-version", stage)
    tsc_version = lock["node_modules/typescript"]["version"]
    require((version["exit_code"], stdout.strip(), stderr), (0, f"Version {tsc_version}", ""), "locked TypeScript")
    ts_command = [
        str(tsc), "--strict", "--noEmit", "--target", "ES2022", "--module", "nodenext",
        "--moduleResolution", "nodenext", "--pretty", "false",
    ]
    results = {}
    for name, filename, flags, marker in (
        ("ts-positive", positive.name, [], None),
        ("ts-unmasked", negative, [], r"@ts-expect-error (TS\d+)"),
        ("ts-exact-optional", positive.name, ["--exactOptionalPropertyTypes"], r"exact-option (TS\d+)"),
    ):
        info, stdout, stderr = run_compiler(ts_command + flags + [filename], output, name, stage)
        expected = diagnostic_markers(source, marker) if marker else []
        actual = [
            (int(line), code) for line, code in re.findall(rf"^{re.escape(filename)}\((\d+),\d+\): error (TS\d+):", stdout, re.M)
        ]
        all_errors = re.findall(r"\berror TS\d+:", stdout + stderr)
        require((info["exit_code"] != 0, len(all_errors), actual), (bool(expected), len(expected), expected), name)
        results[name] = info | {"diagnostics": actual}

    reject = TOOLS / "sdk/schema_static_rust_reject.rs"
    command = build["command"].copy()
    command[2:5] = [str(reject), "--emit=metadata", "--out-dir", str(output)]
    info, stdout, stderr = run_compiler(command + ["--error-format=json"], output, "rust-reject", output)
    diagnostics = [json.loads(line) for line in stderr.splitlines()]
    errors = [row for row in diagnostics if row["level"] == "error" and row["spans"]]
    actual = [
        (span["line_start"], row["code"]["code"])
        for row in errors for span in row["spans"] if span["is_primary"] and Path(span["file_name"]) == reject
    ]
    expected = diagnostic_markers(reject.read_text(encoding="utf-8"), r"rejects (E\d+)")
    require((info["exit_code"], len(errors), actual, stdout), (1, len(expected), expected, ""), "native Rust compile failures")
    results["rust-reject"] = info | {"diagnostics": actual}
    return {
        "typescript": tsc_version, "tsc_sha256": file_hash(tsc),
        "tsc_declarations_sha256": declarations_digest(tsc.parent),
        "pi_declarations_sha256": declarations_digest(schema / "dist"),
        "typebox": pin | {
            "path": str(typebox), "runtime_path": str(runtime_typebox),
            "package_sha256": file_hash(typebox / "package.json"),
            "declarations_sha256": declarations_digest(typebox / "build"),
        },
        "checks": results,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True, help="the frozen Pi 1.6.1 source and published install")
    parser.add_argument("--tsc", type=Path, required=True, help="native TypeScript from the Pi source lock")
    parser.add_argument("--typebox", type=Path, help="locked TypeBox installation with the published .d.mts files")
    parser.add_argument("--cargo-log", type=Path, required=True, help="Cargo artifact report from one Rust release build")
    parser.add_argument("--output", type=Path, required=True, help="new directory for raw outputs and report")
    args = parser.parse_args()
    snapshot, output = args.snapshot.resolve(strict=True), args.output.resolve()
    sources = [f"{SCHEMA}/src/{name}.ts" for name in (
        "index", "builders", "typebox-static", "types", "compiler", "validator", "coerce", "checks", "explain",
    )] + [f"{SCHEMA}/test/{name}.test.ts" for name in ("builders", "typebox-static", "coerce-typebox", "validator")]
    dist = [("schema", name) for name in ("index.js", "index.d.ts", "builders.d.ts")]
    baseline = verify_baseline(snapshot, sources, dist)
    baseline["schema_npm_sha256"] = file_hash(snapshot.parent / "earendil-works-pi-schema-1.6.1.tgz")
    output.mkdir()
    fixture = output / "inputs.json"
    shutil.copyfile(FIXTURE, fixture)
    build = build_probe(args.cargo_log.resolve(strict=True), output, source=TOOLS / "sdk/observe_schema_static_host.rs", release=True)
    commands = {
        **{f"pi-{index}": [
            "node", "--experimental-import-meta-resolve", str(TOOLS / "sdk/observe_schema_static_host.mjs"),
            str(snapshot), str(fixture),
        ] for index in range(1, 4)},
        "rust": [build["exe"], str(fixture)],
    }
    traces, observations = {}, {}
    for name, command in commands.items():
        observed = run_json(command, REPO_ROOT)
        traces[name] = observed.pop("trace")
        (output / f"{name}.json").write_bytes(observed.pop("stdout").encode("utf-8"))
        observations[name] = observed
    for name in ("pi-2", "pi-3"):
        require(observations[name]["stdout_sha256"], observations["pi-1"]["stdout_sha256"], "repeatable Pi trace")
    result = compare(read(fixture), traces["pi-1"], traces["rust"])
    typebox = args.typebox or snapshot / "node_modules/typebox"
    compilers = compile_types(snapshot, args.tsc.resolve(strict=True), typebox.resolve(strict=True), output, build)
    write(output / "report.json", {
        "baseline": baseline, "candidate": build, "inputs_sha256": file_hash(fixture),
        "observations": observations, "compilers": compilers, **result,
    })
    print(json.dumps(result["counts"] | {
        "retained": len(result["retained"]), "differences": [row["id"] for row in result["differences"]],
        "passed": result["passed"],
    }))
    return 0 if result["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
