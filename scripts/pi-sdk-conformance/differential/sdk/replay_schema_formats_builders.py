"""Compare the published Pi 1.6.1 format and builder interfaces with Rust release."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import FIXTURE_DIR, REPO_ROOT, file_hash, run_json
from sdk.replay_schema_corpus import SCHEMA, TOOLS, build_probe, equal_json, read, write
from lifecycle.replay_telemetry import require, verify_baseline


FIXTURE = FIXTURE_DIR / "schema-formats-builders.json"
ROOT_EXPORTS = sorted("""
    CoercingValidator Optional Validator arr bigint bool bytes compile equal int lit map nul nullable num obj
    oneOf opt recursive str tuple union unknown unsafe
""".split())
CUSTOM_VERDICTS = {
    "custom-name": ([True, True, True, True], [True, False, True, True]),
    "override-standard": ([True, False, False, True], [False, True, False, True]),
    "unregistered-own-name": ([True, True], [True, True]),
    "format-among-assertions": ([False, False, True, False], [False, False, False, False]),
}


def make_fixture() -> dict:
    fixture = read(FIXTURE)
    for name, inputs in fixture["formats"].items():
        inputs.update({"non-string-number": 7, "non-string-null": None})
        if name in ("hostname", "idn-hostname"):
            label = "a" * 63
            inputs.update({
                "label-63": label,
                "label-64": label + "a",
                "host-253": ".".join([label] * 3 + ["b" * 61]),
                "host-254": ".".join([label] * 3 + ["b" * 62]),
            })
        if name == "iri":
            base = "http://[v1.a]/"
            for length in (2047, 2048):
                tail = length - len(base)
                inputs[f"ipv-future-ascii-{length}"] = base + "a" * tail
                inputs[f"ipv-future-utf16-{length}"] = base + "😀" * (tail // 2) + "a" * (tail % 2)
    return fixture


def same(left, right, label):
    require(equal_json(left, right), True, label)


def check_observation(row, label):
    require(row["check"], not row["errors"], label)
    parsed = row["parse"]
    if parsed["ok"]:
        same(parsed["value"], row["coerced"], label)
    else:
        require(bool(parsed["errors"]), True, label)


def observation(errors, coerced, parse_errors=()):
    parsed = {"ok": False, "errors": list(parse_errors)} if parse_errors else {"ok": True, "value": coerced}
    return {"check": not errors, "errors": errors, "coerced": coerced, "parse": parsed}


def retained_shape(id_, pi, rust):
    if id_ == "obj-proto-key":
        base = {"type": "object", "required": ["__proto__"], "additionalProperties": False}
        require(pi, base | {"properties": {}}, id_)
        require(rust, base | {"properties": {"__proto__": {"type": "integer"}}}, id_)
        return "own-json-key"
    if id_ == "obj-keys":
        require(list(pi["properties"]), ["2", "11", "label", "z"], id_)
        require(list(rust["properties"]), ["11", "label", "2", "z"], id_)
        require(pi["required"], ["2", "11", "z"], id_)
        require(rust["required"], pi["required"], id_)
        if equal_json(pi, rust):
            return "object-key-serialization-order"
    return None


def retained_input(id_, index, input_, pi, rust):
    if id_ == "obj-proto-key" and index != 0:
        value = input_["__proto__"]
        extra = [["/__proto__", "additionalProperties", "unknown field"]]
        type_error = [["/__proto__", "type", "expected integer, got string"]]
        require(pi, observation(extra, input_, extra), id_)
        expected = {
            1: observation([], input_),
            2: observation(type_error, {"__proto__": 2}),
            3: observation(type_error, input_, type_error),
        }
        require(rust, expected[index], f"{id_}/{value}")
        return "own-json-key"
    if id_ == "bigint":
        type_name, decimal = (("integer", "3"), ("string", "3"), ("null", "0"))[index]
        errors = [["", "type", f"expected bigint, got {type_name}"]]
        require(pi, observation(errors, {"host": "bigint", "decimal": decimal}), id_)
        require(rust, observation(errors, input_, errors), id_)
        return "host-bigint-conversion"
    return None


def compare(fixture, pi, rust) -> dict:
    require(pi["root_exports"], ROOT_EXPORTS, "Pi Schema root exports")
    require(pi["format_exports"], ["formats"], "Pi formats exports")
    for side in (pi, rust):
        require(side["format_names"], sorted(fixture["formats"]), "format registry keys")
        require(side["optional_schema"], {"type": "integer"}, "optional wrapper child")

    counts = {"formats": 0, "format_modes": 0, "format_options": 0, "builders": 0, "builder_inputs": 0}
    retained, differences = [], []
    for group, samples in (("standard", fixture["formats"]), ("format_options", fixture["format_options"])):
        for side in (pi, rust):
            require([row["id"] for row in side[group]], list(samples), group)
        for pi_group, rust_group in zip(pi[group], rust[group], strict=True):
            name = pi_group["id"]
            is_standard = group == "standard"
            if is_standard:
                inputs = samples[name]
                # Test positives and negatives through the exported predicate itself.
                require({row["direct"] for row in pi_group["rows"]}, {True, False, None}, name)
            else:
                inputs = {str(i): value for i, value in enumerate(samples[name]["inputs"])}
            mode_keys = ["default", "disabled", "standard"] + ([] if is_standard else ["custom"])
            for side in (pi_group, rust_group):
                require([row["id"] for row in side["rows"]], list(inputs), name)
                if not is_standard:
                    for mode, expected in zip(("standard", "custom"), CUSTOM_VERDICTS[name], strict=True):
                        require([row["modes"][mode]["check"] for row in side["rows"]], expected, f"{name}/{mode}")
            for left, right in zip(pi_group["rows"], rust_group["rows"], strict=True):
                id_ = f"{name}/{left['id']}"
                value = inputs[left["id"]]
                for row in (left, right):
                    require(list(row["modes"]), mode_keys, id_)
                    same(row["modes"]["default"], row["modes"]["disabled"], id_)
                    for trace in row["modes"].values():
                        check_observation(trace, id_)
                    if is_standard:
                        expect = [] if row["direct"] is not False else [["/bucket~1~0/0", "format", f"expected format {name}"]]
                        for mode, trace in row["modes"].items():
                            require(trace["errors"], expect if mode == "standard" else [], id_)
                            same(trace["coerced"], {"bucket/~": [value]}, id_)
                counts["format_modes"] += len(mode_keys)
                counts["formats" if is_standard else "format_options"] += 1
                if not equal_json(left, right):
                    differences.append({"id": id_, "pi": left, "rust": right})

    for side in (pi, rust):
        require([row["id"] for row in side["builders"]], list(fixture["builders"]), "builders")
    for left, right in zip(pi["builders"], rust["builders"], strict=True):
        id_ = left["id"]
        case = fixture["builders"][id_]
        left_schema, right_schema = (json.loads(row["schema_json"]) for row in (left, right))
        for builder in (left, right):
            require(len(builder["rows"]), len(case["inputs"]), id_)
            for row in builder["rows"]:
                check_observation(row, id_)
        if "json_declaration" in case:
            same(left_schema, case["json_declaration"], id_)
        shape_kind = retained_shape(id_, left_schema, right_schema)
        if shape_kind:
            retained.append({"id": id_, "kind": shape_kind})
        elif not equal_json(left_schema, right_schema):
            differences.append({"id": id_, "field": "schema", "pi": left_schema, "rust": right_schema})
        for index, (pi_row, rust_row) in enumerate(zip(left["rows"], right["rows"], strict=True)):
            case_id = f"{id_}/{index}"
            input_kind = retained_input(id_, index, case["inputs"][index], pi_row, rust_row)
            if input_kind:
                retained.append({"id": case_id, "kind": input_kind})
            elif not equal_json(pi_row, rust_row):
                differences.append({"id": case_id, "pi": pi_row, "rust": rust_row})
        counts["builders"] += 1
        counts["builder_inputs"] += len(case["inputs"])
    return {"counts": counts, "retained": retained, "differences": differences, "passed": not differences}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", type=Path, required=True, help="the verified Pi 1.6.1 source and npm install")
    parser.add_argument("--cargo-log", type=Path, required=True, help="artifact log for a Cargo release build")
    parser.add_argument("--output", type=Path, required=True, help="new directory for raw output and report")
    args = parser.parse_args()
    snapshot, output = args.snapshot.resolve(strict=True), args.output.resolve()
    sources = [f"{SCHEMA}/src/{name}.ts" for name in ("index", "builders", "types", "compiler", "validator", "coerce", "explain")]
    sources += [f"{SCHEMA}/{path}" for path in ("package.json", "test/builders.test.ts", "test/validator.test.ts")]
    sources += sorted(path.relative_to(snapshot).as_posix() for path in (snapshot / SCHEMA / "src/formats").rglob("*.ts"))
    dist = [("schema", name) for name in ("index.js", "index.d.ts", "builders.js", "builders.d.ts", "formats/index.js")]
    baseline = verify_baseline(snapshot, sources, dist)
    baseline["schema_npm_sha256"] = file_hash(snapshot.parent / "earendil-works-pi-schema-1.6.1.tgz")
    output.mkdir()
    inputs = output / "inputs.json"
    fixture = make_fixture()
    write(inputs, fixture)
    source = TOOLS / "sdk/observe_schema_formats_builders.rs"
    build = build_probe(args.cargo_log.resolve(strict=True), output, source=source, release=True)
    js_source = TOOLS / "sdk/observe_schema_formats_builders.mjs"
    commands = {
        **{f"pi-{index}": ["node", "--experimental-import-meta-resolve", str(js_source), str(snapshot), str(inputs)]
           for index in range(1, 4)},
        "rust": [build["exe"], str(inputs)],
    }
    traces, observations = {}, {}
    for name, command in commands.items():
        observed = run_json(command, REPO_ROOT)
        traces[name] = observed.pop("trace")
        (output / f"{name}.json").write_bytes(observed.pop("stdout").encode("utf-8"))
        observations[name] = observed
    for name in ("pi-2", "pi-3"):
        require(observations[name]["stdout_sha256"], observations["pi-1"]["stdout_sha256"], "repeatable Pi trace")
    result = compare(fixture, traces["pi-1"], traces["rust"])
    write(output / "report.json", {
        "baseline": baseline, "candidate": build, "observations": observations,
        "inputs": {"fixture_sha256": file_hash(FIXTURE), "expanded_sha256": file_hash(inputs)}, **result,
    })
    print(json.dumps(result["counts"] | {
        "retained": len(result["retained"]), "differences": [row["id"] for row in result["differences"]],
        "passed": result["passed"],
    }))
    return 0 if result["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
