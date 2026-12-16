"""Compare the bundled and registered catalogs exported by public Pi and Rust SDKs."""

from __future__ import annotations

import argparse
import hashlib
import json
import platform
import subprocess
import sys
import tarfile
from collections import Counter
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import DIFFERENTIAL_PATH, REPO_ROOT, file_hash, runtime_environment
from lifecycle.replay_telemetry import require, verify_baseline

sys.path.insert(0, str(REPO_ROOT / "scripts/pi-catalog"))
from pack import compare, index, parse, published_reference, snapshot_reference

OBSERVER = REPO_ROOT / DIFFERENTIAL_PATH / "tools/catalog/observe_model_catalog.mjs"
AI_ARCHIVE = "192c407bd69c06358c68519aa6290adc8362b132bee9117480c7604456d5073b"
SOURCE_ROOT = "packages/ai/src/providers"
DIST_ROOT = "dist/providers"
RUST_PROBE = "paired_catalog::observe_model_catalog"
PREFIX = b"CATALOG_EXPORT "
FIELDS = frozenset(("api", "input", "inputLimits", "reasoning", "thinkingLevelMap",
                    "thinkingEfforts", "contextWindow", "maxTokens", "cost", "output"))
COUNTS = {"chat": 1696, "image": 74, "classifier": 81}


def release(snapshot):
    install = snapshot.parent
    package = install / "node_modules/@earendil-works/pi-ai"
    archive_path = install / "earendil-works-pi-ai-1.6.1.tgz"
    require(file_hash(archive_path), AI_ARCHIVE, "npm AI archive")
    namespace_paths = f"package/{DIST_ROOT}/"
    with tarfile.open(archive_path) as archive:
        files = [name for name in archive.getnames() if any((
            name == "package/package.json",
            name.startswith("package/dist/") and name.endswith((".js", ".json")),
        ))]
        require(len(files), len(set(files)), "unique npm runtime paths")
        providers = sorted(name.removeprefix(namespace_paths).removesuffix(".models.js")
                           for name in files if name.startswith(namespace_paths)
                           and name.endswith(".models.js"))
        require(len(providers), 43, "public model namespaces")
        manifest = {}
        for name in sorted(files):
            with archive.extractfile(name) as stream:
                sealed = stream.read()
            installed = package / name.removeprefix("package/")
            require(installed.read_bytes() == sealed, True, f"published bytes {name}")
            manifest[name] = hashlib.sha256(sealed).hexdigest()

    sources = [f"packages/ai/src/{name}.ts" for name in ("models", "model-catalog", "models.generated")]
    sources.extend(f"{SOURCE_ROOT}/{name}.ts" for name in ("all", *(f"{p}.models" for p in providers)))
    sources.append("nix/model-catalog.json")
    baseline = verify_baseline(snapshot, sources, ())
    packaged_data = package / DIST_ROOT / "data"
    static_reference, static_identity = snapshot_reference(packaged_data)
    with tarfile.open(install / "pi-1.6.1-source.tar.gz") as archive:
        for provider in providers:
            relative = f"{SOURCE_ROOT}/data/{provider}.json"
            with archive.extractfile(f"pi-1.6.1/{relative}") as stream:
                require(stream.read() == (packaged_data / f"{provider}.json").read_bytes(), True, relative)
    nix, nix_identity = published_reference(install / "model-catalog.json", snapshot / "nix/model-catalog.json")
    return providers, static_reference, nix, {
        **baseline, "npm_archive_sha256": AI_ARCHIVE,
        "npm_runtime_files": len(manifest),
        "npm_runtime_manifest_sha256": hashlib.sha256(
            "".join(f"{digest}  {name}\n" for name, digest in manifest.items()).encode()
        ).hexdigest(),
        "published_data": static_identity,
        "nix_input": nix_identity,
    }


def run(command, output, name):
    completed = subprocess.run(command, cwd=REPO_ROOT, check=False, capture_output=True,
                               env=runtime_environment(), timeout=60)
    (output / f"{name}.stdout").write_bytes(completed.stdout)
    (output / f"{name}.stderr").write_bytes(completed.stderr)
    require(completed.returncode, 0, f"{name} public SDK observer")
    if name == "rust":
        lines = [line.removeprefix(PREFIX) for line in completed.stdout.splitlines() if line.startswith(PREFIX)]
        require(len(lines), 1, "one Rust export")
        raw = lines[0] + b"\n"
    else:
        raw = completed.stdout
    path = output / f"{name}.json"
    trace = parse(raw, path)
    require(trace["runtime"], name, "export runtime")
    path.write_bytes(raw)
    return trace, {"command": command, "exit": completed.returncode, "export_sha256": file_hash(path),
                   "stdout_sha256": file_hash(output / f"{name}.stdout"),
                   "stderr_sha256": file_hash(output / f"{name}.stderr")}


def by_provider(left, right, diff):
    counts = {}
    for provider, operation, _ in sorted(left.keys() | right.keys()):
        counts.setdefault(provider, {"pi": Counter(), "rust": Counter(), "fields": Counter()})
    for label, rows in (("pi", right), ("rust", left)):
        for provider, operation, _ in rows:
            counts[provider][label][operation] += 1
    for row in diff["changed"]:
        for field in {change["path"][0] for change in row["fields"]}:
            counts[row["provider"]]["fields"][field] += 1
    return counts


def public_comparison(rust, upstream):
    comparison = compare(rust, upstream)
    requested_rows = 0
    fields = Counter()
    for row in comparison["changed"]:
        changed = {change["path"][0] for change in row["fields"]} & FIELDS
        requested_rows += bool(changed)
        fields.update(changed)
    return {
        **comparison, "requested_rows_changed": requested_rows, "requested_fields": fields,
        "providers": by_provider(rust, upstream, comparison),
    }


def summarize(pi, rust, providers):
    comparisons = {}
    for surface in ("catalog", "models"):
        require(sorted(pi[surface]), providers, f"Pi {surface} providers")
        source = index(pi[surface], Path("pi.json"))
        candidate = index(rust[surface], Path("rust.json"))
        require(dict(Counter(kind for _, kind, _ in source)), COUNTS, f"Pi {surface} records")
        comparisons[surface] = public_comparison(candidate, source)
    return comparisons


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", required=True, type=Path)
    parser.add_argument("--rust-executable", required=True, type=Path)
    parser.add_argument("--output-dir", required=True, type=Path)
    args = parser.parse_args(argv)
    try:
        snapshot = args.snapshot.resolve(strict=True)
        executable = args.rust_executable.resolve(strict=True)
        providers, reference, nix, identity = release(snapshot)
        exe_sha = file_hash(executable)
        output = args.output_dir.resolve()
        output.mkdir(parents=True)
        pi, pi_run = run(["node", "--experimental-import-meta-resolve", str(OBSERVER),
                          str(snapshot.parent), *providers], output, "pi")
        actual = index(pi["catalog"], output / "pi.json")
        require(actual == reference, True, "public Pi records equal published shards")
        nix_diff = compare(actual, nix)
        require((nix_diff["only_opi"], nix_diff["only_reference"], nix_diff["changed"]), ([], [], [{
            "provider": "openrouter", "type": "chat", "id": "deepseek/deepseek-v4-pro",
            "fields": [{"path": ["cost", "input"], "opi": 0.85697, "reference": 0.86711}],
        }]), "published SDK versus Nix pin")
        rust, rust_run = run([str(executable), "--ignored", "--exact", RUST_PROBE, "--nocapture"], output, "rust")
        require(file_hash(executable), exe_sha, "candidate bytes run")
        comparisons = summarize(pi, rust, providers)
        success = all(not (d["only_opi"] or d["only_reference"] or d["changed"])
                      for d in comparisons.values())
        report = {
            "status": "match" if success else "differences", "platform": platform.platform(),
            "pi": {**identity, **pi_run, "generated_at_ms": pi["generation"]},
            "rust": {**rust_run, "executable_sha256": exe_sha, "revision": rust["generation"]},
            "nix_difference": nix_diff["changed"], "comparisons": comparisons,
        }
        (output / "report.json").write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8", newline="\n")
        print(json.dumps({"status": report["status"], "report": str(output / "report.json"),
                          **{layer: data["counts"] for layer, data in comparisons.items()}}))
        return 0 if success else 1
    except (KeyError, OSError, ValueError, subprocess.SubprocessError) as exc:
        parser.exit(2, f"catalog replay: {exc}\n")


if __name__ == "__main__":
    sys.exit(main())
