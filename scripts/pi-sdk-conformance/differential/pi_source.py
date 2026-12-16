"""Prepare Pi source builds and identify the inputs used by local replays."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import urllib.request

from common import file_hash, runtime_environment


PACKAGES = ("telemetry", "schema", "ai", "agent")
CATALOG_PIN = "nix/model-catalog.json"


def package_name(package):
    return "@earendil-works/pi-" + ("agent-core" if package == "agent" else package)


def inputs(source):
    """Only the workspace manifests and sources used to build the selected packages."""
    lock = json.loads((source / "package-lock.json").read_bytes())
    paths = {"package.json", "package-lock.json", "tsconfig.base.json", CATALOG_PIN}
    for key, row in lock["packages"].items():
        if row.get("link"):
            path = Path(row["resolved"])
            if path.is_absolute() or ".." in path.parts or not path.parts or path.parts[0] not in ("apps", "packages"):
                raise ValueError("expected a local Pi workspace link")
            paths.add((path / "package.json").as_posix())
    for package in PACKAGES:
        base = source / "packages" / package
        paths.update(f"packages/{package}/{name}" for name in ("package.json", "tsconfig.build.json"))
        for item in (base / "src").rglob("*"):
            if item.is_file() and not item.is_relative_to(base / "src/providers/data"):
                paths.add(item.relative_to(source).as_posix())
    paths.update(f"packages/ai/scripts/{name}.ts" for name in ("hydrate-model-catalog", "model-data"))
    return sorted(paths)


def digest(root, paths):
    h = hashlib.sha256()
    for name in paths:
        h.update(f"{file_hash(root / name)}  {name}\n".encode())
    return h.hexdigest()


def identify(source):
    versions = {}
    for package in PACKAGES:
        manifest = json.loads((source / "packages" / package / "package.json").read_bytes())
        if manifest["name"] != package_name(package):
            raise ValueError(f"unexpected Pi package for {package}")
        versions[package] = manifest["version"]
    if len(set(versions.values())) != 1:
        raise ValueError(f"mixed Pi versions {versions}")
    revision = None
    if (source / ".git").exists():
        dirty = subprocess.check_output(["git", "status", "--porcelain"], cwd=source)
        if not dirty:
            revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=source, text=True).strip()
    return {"kind": "local-source", "source": str(source), "revision": revision,
            "version": versions["agent"], "source_sha256": digest(source, inputs(source)),
            "lock_sha256": file_hash(source / "package-lock.json"),
            "catalog": json.loads((source / CATALOG_PIN).read_bytes())["revision"]}


def build_digest(root):
    paths = []
    for package in PACKAGES:
        local = root / "packages" / package
        installed = root / "node_modules" / package_name(package)
        if not installed.samefile(local) or not (local / "dist/index.js").is_file():
            raise ValueError(f"expected the built Pi workspace package {package}")
        paths.extend(item.relative_to(root).as_posix() for item in (local / "dist").rglob("*") if item.is_file())
    return digest(root, sorted(paths))


def verify_build(root):
    record = json.loads((root / "pi-source.json").read_bytes())
    identity = identify(Path(record["source"]))
    if (record != {**identity, "dist_sha256": build_digest(root)}
            or identify(root)["source_sha256"] != identity["source_sha256"]):
        raise ValueError("Pi build or source changed, prepare a fresh build")
    return record


def agent_arguments(parser, argv=None):
    """Retain the positional release for Agent consumers built from a Cargo log."""
    target = parser.add_mutually_exclusive_group()
    target.add_argument("--snapshot", type=Path, help="frozen Pi 1.6.1 release")
    target.add_argument("--source-build", type=Path, help="prepared local Pi build")
    parser.add_argument("legacy_target", type=Path, nargs="?", help="positional release snapshot")
    parser.add_argument("cargo_log", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_intermixed_args(argv)
    if sum(path is not None for path in (args.snapshot, args.source_build, args.legacy_target)) != 1:
        parser.error("select one --snapshot, --source-build or positional release")
    args.snapshot = args.snapshot or args.legacy_target
    return args


def selected_cases(available, names):
    """Select exact names once in fixture order, including all steps of a group."""
    if not available:
        raise ValueError("empty Agent fixture")
    if names is None:
        return available
    if not names or len(names) != len(set(names)) or not set(names).issubset(available):
        raise ValueError("expected distinct Agent cases from " + ", ".join(available))
    return {name: value for name, value in available.items() if name in names}


def agent_target(args, sources, dist):
    """Resolve the installation used by both Agent and AI observers."""
    if args.source_build:
        install = args.source_build.resolve(strict=True)
        return install, verify_build(install)
    from pi_release import verify_baseline

    snapshot = args.snapshot.resolve(strict=True)
    baseline = verify_baseline(snapshot, sources, dist)
    for name in ("agent-loop.js", "agent.js", "index.js"):
        entry = f"node_modules/@earendil-works/pi-agent-core/dist/{name}"
        baseline["dist"][entry] = file_hash(snapshot.parent / entry)
    return snapshot.parent, baseline


def check_agent_target(install, baseline):
    if baseline["kind"] == "local-source" and verify_build(install) != baseline:
        raise ValueError("Pi source build changed during replay")


def ai_runtime(root, entries):
    """Identify direct observer imports. An unpacked dist alone cannot prove a Git revision."""
    if (root / "pi-source.json").exists():
        identity = verify_build(root)
    else:
        manifest = json.loads((root / "packages/ai/package.json").read_bytes())
        if manifest.get("name") != package_name("ai") or not manifest.get("version"):
            raise ValueError("expected the Pi AI package")
        identity = {"kind": "snapshot", "version": manifest["version"], "revision": None}
    return {**identity, "snapshot": str(root), "entries": {name: file_hash(root / name) for name in entries}}


def prepare(source, root, catalog=None):
    source = source.resolve(strict=True)
    root = root.resolve()
    if root.is_relative_to(source):
        raise ValueError("place the build outside the Pi source")
    identity = identify(source)
    pin = identity["catalog"]
    if not re.fullmatch(r"sha256-[a-f0-9]{64}", pin):
        raise ValueError("invalid model catalog revision")
    root.mkdir(parents=True, exist_ok=False)
    for name in inputs(source):
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source / name, path)
    if catalog:
        data = catalog.read_bytes()
    else:
        url = f"https://pi.dev/api/models/revisions/{pin}?types=chat,image,classifier"
        with urllib.request.urlopen(url, timeout=45) as response:
            data = response.read()
    if "sha256-" + hashlib.sha256(data).hexdigest() != pin:
        raise ValueError("model catalog differs from Pi pin")
    (root / "models.all.json").write_bytes(data)
    env = runtime_environment()
    for name in ("APPDATA", "LOCALAPPDATA", "COMSPEC", "PATHEXT", "USERPROFILE", "HOME", "PROGRAMFILES"):
        if name in os.environ:
            env[name] = os.environ[name]
    npm = shutil.which("npm.cmd" if os.name == "nt" else "npm")
    if not npm:
        raise ValueError("npm is required to prepare a source build")
    subprocess.run([npm, "ci", "--ignore-scripts", "--no-audit", "--no-fund", "--prefer-offline",
                    "--include-workspace-root", *(f"--workspace=packages/{name}" for name in PACKAGES)],
                   env=env, cwd=root, check=True)
    subprocess.run(["node", "scripts/hydrate-model-catalog.ts", str(root / "models.all.json")],
                   env=runtime_environment(), cwd=root / "packages/ai", check=True)
    for package in PACKAGES:
        base = root / "packages" / package
        subprocess.run(["node", str(root / "node_modules/typescript/bin/tsc"), "-p", "tsconfig.build.json"],
                       env=env, cwd=base, check=True)
        if package == "ai":
            shutil.copytree(base / "src/providers/data", base / "dist/providers/data", dirs_exist_ok=True)
    record = {**identity, "dist_sha256": build_digest(root)}
    (root / "pi-source.json").write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")
    return verify_build(root)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--catalog", type=Path, help="local models.all.json matching the source pin")
    args = parser.parse_args()
    print(json.dumps(prepare(args.source, args.output, args.catalog)))
