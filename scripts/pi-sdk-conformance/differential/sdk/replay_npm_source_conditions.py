"""Observe export selection, module loading and type checking as separate steps."""

from __future__ import annotations

import argparse
import json
import os
import platform
import re
import subprocess
import tarfile
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import FIXTURE_DIR, REPO_ROOT, file_hash, runtime_environment
from sdk.replay_schema_corpus import build_probe, write
from lifecycle.replay_telemetry import PI_REVISION, PI_SOURCE_LOCK_SHA, PI_SOURCE_SHA, require


TOOLS = Path(__file__).resolve().parents[1] / "tools"
JS = TOOLS / "sdk/observe_npm_source_conditions.mjs"
RUST = TOOLS / "sdk/observe_npm_source_conditions.rs"
INPUT = FIXTURE_DIR / "npm-source-conditions.json"
TYPES = FIXTURE_DIR / "npm-source-consumer.mts"
PACKAGE_HASHES = {
    "schema": "b3409305a532c0b2b69617befb197126d75d489310dfcc9c6e4d1da929a50476",
    "telemetry": "38b6517629455dd964c745ad5685460d207ba1da695ee9bef9b76106f4d8fe17",
}
ENTRIES = (
    ("schema", ".", "index"),
    ("schema", "./formats", "formats/index"),
    ("telemetry", ".", "index"),
    ("telemetry", "./render", "render"),
    ("telemetry", "./testing", "testing/index"),
)
RUST_ENTRIES = (
    "opi_ai::schema::{builders,compile}",
    "opi_ai::schema::standard_formats",
    "opi_telemetry::{telemetry_now,memory::Recorder}",
    "opi_telemetry::render::render_trace",
    "opi_telemetry::testing::adapter_conformance",
)
TSC_ERRORS = ("2322", "2345", "2322", "2740", "2322")
RUST_EXTERNS = frozenset({"opi_ai", "opi_telemetry", "serde_json"})
STAMP = {"node": "v24.13.0", "bun": "1.4.4+38afee6c8", "tsc": "Version 7.0.2"}
CONDITIONS = ("npm-default", "npm-source", "workspace-source")


def specifier(package, subpath):
    return f"@earendil-works/pi-{package}" + ("" if subpath == "." else subpath[1:])


def capture(command, cwd):
    result = subprocess.run(
        list(map(str, command)), cwd=cwd, env=runtime_environment(), capture_output=True, timeout=60,
    )
    return {
        "command": list(map(str, command)), "exit_code": result.returncode,
        "stdout": result.stdout.decode("utf-8"), "stderr": result.stderr.decode("utf-8"),
    }


def extract(archive, prefix, root, include=lambda name: True):
    selected = {}
    for member in archive:
        if not member.isfile() or not member.name.startswith(prefix):
            continue
        name = member.name.removeprefix(prefix)
        if not include(name):
            continue
        path = root / name
        if not path.resolve().is_relative_to(root.resolve()) or name in selected:
            raise ValueError(f"invalid archive path: {member.name}")
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(archive.extractfile(member).read())
        selected[name] = file_hash(path)
    return selected


def prepare(release, output, node):
    npm = output / "npm"
    workspace = output / "workspace"
    source = release / "pi-1.6.1-source.tar.gz"
    require(file_hash(source), PI_SOURCE_SHA, "source archive SHA-256")
    inputs = {"npm": {}, "workspace": {}}
    for package, digest in PACKAGE_HASHES.items():
        tarball = release / f"earendil-works-pi-{package}-1.6.1.tgz"
        require(file_hash(tarball), digest, tarball.name)
        dist = npm / "node_modules" / specifier(package, ".")
        checkout = workspace / "packages" / package
        with tarfile.open(tarball) as archive:
            inputs["npm"][package] = extract(archive, "package/", dist)
        with tarfile.open(source) as archive:
            inputs["workspace"][package] = extract(
                archive, f"pi-1.6.1/packages/{package}/", checkout,
                lambda name: name == "package.json" or name.startswith("src/"),
            )
        published, checked_out = [
            json.loads((root / "package.json").read_bytes()) for root in (dist, checkout)
        ]
        for manifest in (published, checked_out):
            require(manifest["name"], specifier(package, "."), package)
            require(manifest["version"], "1.6.1", package)
        require(published["exports"], checked_out["exports"], f"{package} matching export maps")
        relevant = {key: stem for owner, key, stem in ENTRIES if owner == package}
        require(list(published["exports"]), list(relevant), f"{package} subpaths")
        for key, stem in relevant.items():
            name = specifier(package, key)
            branches = {
                "source": f"./src/{stem}.ts", "types": f"./dist/{stem}.d.ts", "import": f"./dist/{stem}.js",
            }
            require(list(published["exports"][key].items()), list(branches.items()), f"{name} branch order")
            for condition, target in branches.items():
                require(target[2:] in inputs["npm"][package], condition != "source", f"{name} npm {condition}")
            require(branches["source"][2:] in inputs["workspace"][package], True, f"{name} source control")
        require(any(name.startswith("src/") for name in inputs["npm"][package]), False, f"{package} ships src")
        link = workspace / "node_modules" / specifier(package, ".")
        link.parent.mkdir(parents=True, exist_ok=True)
        result = capture([
            node, "--eval", "require('node:fs').symlinkSync(process.argv[1], process.argv[2], 'junction')",
            checkout, link,
        ], workspace)
        require(result["exit_code"], 0, f"link source workspace: {result}")
    for root in (npm, workspace):
        (root / JS.name).write_bytes(JS.read_bytes())
        (root / TYPES.name).write_bytes(TYPES.read_bytes())
        invalid = TYPES.read_text(encoding="utf-8").replace("// @ts-expect-error", "// reject")
        (root / "invalid.mts").write_text(invalid, encoding="utf-8")
    return inputs


def same_path(actual, expected, label):
    require(os.path.normcase(os.path.normpath(actual)), os.path.normcase(str(expected.resolve())), label)


def compare_runtime(raw, root, engine, condition, package, subpath, stem):
    name = specifier(package, subpath)
    require(raw["exit_code"], 0, f"{engine} {name} observation process")
    row = json.loads(raw["stdout"])
    require(row["specifier"], name, "consumer specifier")
    phases = row["phases"]
    failed = condition == "npm-source"
    relative = f"dist/{stem}.js" if condition == "npm-default" else f"src/{stem}.ts"
    target = root / "node_modules" / specifier(package, ".") / relative
    require([p["phase"] for p in phases], ["resolve", "import"] + ([] if failed else ["first-call"]),
            f"{engine} {condition} {name} phases")
    if failed and engine == "bun":
        require(phases[0]["error"]["code"], "ERR_MODULE_NOT_FOUND", f"Bun {name} resolve error")
        require(specifier(package, ".") in phases[0]["error"]["message"], True, f"Bun {name} resolve package")
        resolved = None
    else:
        same_path(phases[0]["target"], target, f"{engine} {condition} {name} target")
        require(phases[0]["present"], not failed, f"{engine} {name} target presence")
        resolved = relative
    if failed:
        error = phases[1]["error"]
        require(error["code"], "ERR_MODULE_NOT_FOUND", f"{engine} {name} import error")
        if engine == "node":
            require(str(target).replace("\\", "/") in error["message"].replace("\\", "/"), True,
                    f"Node {name} fails at its own missing target")
        else:
            require(specifier(package, ".") in error["message"], True, f"Bun {name} import package")
        return {"target": resolved, "failed_at": "resolve" if engine == "bun" else "import", "code": error["code"]}
    require(bool(phases[1]["exports"]), True, f"{engine} {name} module namespace")
    return {"target": resolved, "exports": phases[1]["exports"], "first_call": phases[2]["value"]}


def compare_types(valid, invalid, root, condition):
    require(valid["exit_code"], 0, f"{condition} valid compile: {valid['stdout'][-4000:]}")
    require(invalid["exit_code"] != 0, True, f"{condition} invalid compile")
    output = valid["stdout"]
    checked = {}
    for package, subpath, stem in ENTRIES:
        name = specifier(package, subpath)
        block = re.search(
            rf"^======== Resolving module '{re.escape(name)}' from '[^\n]+?\.mts'.*?\n"
            rf"(.*?)^======== Module name '{re.escape(name)}' was successfully resolved to '([^']+)'",
            output, re.M | re.S,
        )
        if not block:
            raise ValueError(f"missing successful tsc trace for {condition} {name}")
        trace, target = block.groups()
        selected = "source" if condition == "workspace-source" else "types"
        relative = f"src/{stem}.ts" if selected == "source" else f"dist/{stem}.d.ts"
        same_path(target, root / "node_modules" / specifier(package, ".") / relative, f"tsc {name} target")
        matched = re.findall(r"Matched 'exports' condition '([^']+)'", trace)
        fallback = condition == "npm-source"
        require(matched, ["source", "types"] if fallback else [selected], f"tsc {condition} {name} branch order")
        require("Failed to resolve under condition 'source'." in trace, fallback, f"tsc {name} source failure")
        checked[name] = {"target": relative, "source_fallback": fallback}
    expected_lines = [i + 2 for i, line in enumerate(TYPES.read_text(encoding="utf-8").splitlines())
                      if line.startswith("// @ts-expect-error")]
    diagnostic_text = invalid["stdout"] + invalid["stderr"]
    diagnostics = [(int(line), code) for line, code in re.findall(r"invalid\.mts\((\d+),\d+\): error TS(\d+):", diagnostic_text)]
    require(diagnostics, list(zip(expected_lines, TSC_ERRORS, strict=True)), f"{condition} five consumer type errors")
    require(len(re.findall(r"error TS\d+:", diagnostic_text)), len(ENTRIES), f"{condition} diagnostic count")
    for observation, (_, code) in zip(checked.values(), diagnostics, strict=True):
        observation["negative"] = f"TS{code}"
    return checked


def observe_pi(output, node, bun, tsc, type_roots):
    observations = {}
    for condition in CONDITIONS:
        root = output / ("workspace" if condition == "workspace-source" else "npm")
        select = [] if condition == "npm-default" else ["--conditions=source"]
        compiler = [node, tsc, "--noEmit", "--strict", "--skipLibCheck", "--pretty", "false",
                    "--target", "esnext", "--module", "nodenext", "--allowImportingTsExtensions",
                    "--types", "node", "--typeRoots", type_roots]
        if select:
            compiler.extend(["--customConditions", "source"])
        valid = capture([*compiler, "--traceResolution", TYPES.name], root)
        invalid = capture([*compiler, "invalid.mts"], root)
        records = {}
        for engine, command in (("node", [node]), ("bun", [bun, "--no-install"])):
            rows = {}
            for package, subpath, _ in ENTRIES:
                name = specifier(package, subpath)
                rows[name] = capture([*command, *select, root / JS.name, INPUT, name], root)
            records[engine] = rows
        observations[condition] = {"runtime": records, "tsc": {"valid": valid, "invalid": invalid}}
    return observations


def compare_pi(raw, output):
    require(list(raw), list(CONDITIONS), "Pi run conditions")
    projection = {}
    for condition, record in raw.items():
        root = output / ("workspace" if condition == "workspace-source" else "npm")
        observation = {"runtime": {}, "types": compare_types(**record["tsc"], root=root, condition=condition)}
        require(set(record["runtime"]), {"node", "bun"}, f"{condition} runtime inventory")
        for engine, records in record["runtime"].items():
            require(set(records), {specifier(package, subpath) for package, subpath, _ in ENTRIES},
                    f"{engine} {condition} specifier inventory")
            rows = {}
            for package, subpath, stem in ENTRIES:
                name = specifier(package, subpath)
                rows[name] = compare_runtime(records[name], root, engine, condition, package, subpath, stem)
            observation["runtime"][engine] = rows
        projection[condition] = observation
    npm = projection["npm-default"]["runtime"]["node"]
    for condition in ("npm-default", "workspace-source"):
        for engine, rows in projection[condition]["runtime"].items():
            for name, item in rows.items():
                require(item["exports"], npm[name]["exports"], f"{engine} {condition} {name} module exports")
                require(item["first_call"], npm[name]["first_call"], f"{engine} {condition} {name} first call")
    return projection


def bind_cargo_libraries(source, linked):
    """Derive each workspace rlib from the hashed rmeta in the same Cargo row."""
    records = []
    for line in source.read_text(encoding="utf-8-sig").splitlines():
        if not line.startswith("{"):
            continue
        row = json.loads(line)
        if row["reason"] == "compiler-artifact":
            name = row["target"]["name"]
            if name in {"opi_ai", "opi_telemetry"}:
                metadata = [Path(path) for path in row["filenames"] if
                            Path(path).parent.name == "deps" and Path(path).suffix == ".rmeta"
                            and Path(path).name.startswith(f"lib{name}-")]
                require(len(metadata), 1, f"{name} has one feature-specific Cargo artifact")
                library = metadata[0].with_suffix(".rlib")
                require(library.is_file(), True, f"feature-specific library exists: {library}")
                row["filenames"] = [str(library)]
        records.append(json.dumps(row, ensure_ascii=False, separators=(",", ":")))
    linked.write_text("\n".join(records) + "\n", encoding="utf-8", newline="\n")


def rust_diagnostics(run):
    diagnostics = []
    for line in run["stderr"].splitlines():
        diagnostic = json.loads(line)
        if diagnostic.get("level") == "error" and diagnostic["spans"]:
            primary = [span["line_start"] for span in diagnostic["spans"] if span["is_primary"]]
            diagnostics.append((diagnostic["code"]["code"], primary))
    return diagnostics


def compile_rust(output, cargo_logs):
    builds = {}
    source = RUST.read_text(encoding="utf-8").splitlines()
    expected_lines = [i for i, line in enumerate(source, 1) if line.endswith("// reject")]
    tracing_line = next(i for i, line in enumerate(source, 1) if "TelemetryContext::from_span" in line)
    for mode, log in cargo_logs.items():
        link_log = output / f"cargo-link-{mode}.jsonl"
        bind_cargo_libraries(log, link_log)
        build = build_probe(link_log, output, source=RUST, release=True, externs=RUST_EXTERNS,
                            stem=f"observe-{mode}", cargo_native_links=True)
        build["original_cargo_log"] = {"path": str(log), "sha256": file_hash(log)}
        require("default" in build["libraries"]["opi_ai"]["features"], mode == "default", f"{mode} AI profile")
        require("tracing" in build["libraries"]["opi_telemetry"]["features"], mode == "default",
                f"{mode} Telemetry feature unification")
        command = build["command"].copy()
        command += ["--emit=metadata", "--error-format=json"]
        command[command.index("-o") + 1] = output / f"types-{mode}.rmeta"
        negative = capture([*command, "--cfg", "reject_types"], output)
        require(negative["exit_code"], 1, f"{mode} negative compilation")
        require(rust_diagnostics(negative), [("E0308", [line]) for line in expected_lines], f"{mode} type errors")
        tracing = capture([*command, "--cfg", "check_tracing"], output)
        require(tracing["exit_code"], int(mode == "minimal"), f"{mode} tracing adapter visibility")
        require(rust_diagnostics(tracing), [("E0599", [tracing_line])] if mode == "minimal" else [],
                f"{mode} tracing adapter diagnostic")
        build["negative_compile"] = negative
        build["tracing_compile"] = tracing
        builds[mode] = build
    for name in ("opi_ai", "opi_telemetry"):
        digests = {build["libraries"][name]["sha256"] for build in builds.values()}
        require(len(digests), 2, f"{name} must use distinct minimal and default rlibs")
    return builds


def compare_calls(raw, pi, mode):
    require(raw["exit_code"], 0, f"{mode} Rust first calls: {raw['stderr']}")
    actual = json.loads(raw["stdout"])
    expected = {name: row["first_call"] for name, row in pi["npm-default"]["runtime"]["node"].items()}
    require(actual, expected, f"{mode} all five first calls")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", type=Path, required=True, help="directory containing pinned tarballs")
    parser.add_argument("--toolchain", type=Path, required=True, help="locked Pi source workspace with tsc/@types")
    parser.add_argument("--node", type=Path, required=True)
    parser.add_argument("--bun", type=Path, required=True)
    parser.add_argument("--cargo-minimal", type=Path, required=True)
    parser.add_argument("--cargo-default", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    tsc = args.toolchain / "node_modules/typescript/bin/tsc"
    type_roots = args.toolchain / "node_modules/@types"
    require(file_hash(args.toolchain / "package-lock.json"), PI_SOURCE_LOCK_SHA, "source workspace lock")
    win = os.name == "nt"
    platform_package = "win32-x64" if win else "linux-x64"
    tsc_native = args.toolchain / "node_modules/@typescript" / f"typescript-{platform_package}" / "lib" / (
        "tsc.exe" if win else "tsc"
    )
    lock = json.loads((args.toolchain / "package-lock.json").read_bytes())["packages"]
    node_types = type_roots / "node/package.json"
    require(json.loads(node_types.read_bytes())["version"], lock["node_modules/@types/node"]["version"],
            "Node type declarations from the source lock")
    versions = {}
    for name, command in (("node", [args.node, "--version"]), ("bun", [args.bun, "--revision"]),
                          ("tsc", [args.node, tsc, "--version"])):
        result = capture(command, output)
        require(result["exit_code"], 0, f"{name} version command")
        require(result["stdout"].strip(), STAMP[name], name)
        versions[name] = result
    write(output / "toolchain.json", versions)
    packages = prepare(args.release, output, args.node)
    write(output / "inputs.json", packages)
    baseline = None
    files = {}

    def record(label, payload):
        path = output / f"{label}.json"
        write(path, payload)
        files[path.name] = file_hash(path)

    for index in range(1, 4):
        raw = observe_pi(output, args.node, args.bun, tsc, type_roots)
        record(f"pi-only-{index}", raw)
        projection = compare_pi(raw, output)
        if baseline is None:
            baseline = projection
        require(projection, baseline, f"Pi-only round {index}")
    record("projection", baseline)
    builds = compile_rust(output, {"minimal": args.cargo_minimal, "default": args.cargo_default})
    record("rust-builds", builds)
    for index in range(1, 4):
        raw = observe_pi(output, args.node, args.bun, tsc, type_roots)
        rust = {mode: capture([build["exe"], INPUT], output) for mode, build in builds.items()}
        record(f"paired-{index}", {"pi": raw, "rust": rust})
        projection = compare_pi(raw, output)
        require(projection, baseline, f"paired Pi round {index}")
        for mode, observation in rust.items():
            compare_calls(observation, projection, mode)
    write(output / "summary.json", {
        "pi_revision": PI_REVISION, "host": platform.platform(), "versions": STAMP,
        "toolchain_sha256": {
            key: file_hash(path) for key, path in (
                ("node", args.node), ("bun", args.bun), ("tsc_wrapper", tsc),
                ("tsc_native", tsc_native), ("node_types_manifest", node_types),
            )
        },
        "inputs": {str(path.relative_to(REPO_ROOT).as_posix()): file_hash(path) for path in
                   (INPUT, TYPES, JS, RUST, Path(__file__).resolve())},
        "entries": {specifier(package, subpath): rust for (package, subpath, _), rust in
                    zip(ENTRIES, RUST_ENTRIES, strict=True)},
        "pi_only_rounds": 3, "paired_rounds": 3, "rust_release_profiles": list(builds),
        "records": files | {name: file_hash(output / name) for name in ("toolchain.json", "inputs.json")},
    })
    print(f"{platform.system()}: 5 entries, 3 Pi-only and 3 paired rounds, 2 Rust release profiles")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
