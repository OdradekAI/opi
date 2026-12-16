"""Compile the published Pi coding-agent entry with the locked Bun and release flags."""

from __future__ import annotations

import argparse
from hashlib import sha256
from pathlib import Path
import platform
import shutil
import subprocess
import tarfile
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from common import file_hash, runtime_environment
from hosts.replay_host_first_use import write
from auth.replay_radius_profile import PRODUCT_LOCK, verify_product
from lifecycle.replay_telemetry import PI_REVISION, PI_SOURCE_LOCK_SHA, PI_SOURCE_SHA, require


BUN_REVISION = "1.4.4+38afee6c8"
NODE_VERSION = "v24.13.0"
PACKAGE = Path("node_modules/@earendil-works/pi-coding-agent")
ENTRY = "dist/bun/cli.js"
WORKERS = ("src/utils/image-resize-worker.ts", "src/extensions/codemode/worker.ts")
WORKER_DEPS = ("src/utils/image-resize-core.ts", "src/utils/exif-orientation.ts", "src/utils/photon.ts")
COMPILER_FLAGS = (
    "--compile", "--no-compile-autoload-bunfig", "--no-compile-autoload-dotenv",
    "--compile-autoload-package-json",
)
REGISTRARS = (
    "dist/bun-oauth.js", "dist/bedrock-provider.js",
    "dist/auth/oauth/anthropic.js", "dist/api/bedrock-converse-stream.js",
)
SOURCE_PREFIX = "pi-1.6.1/packages/coding-agent/"


def call(argv, cwd, env, name, timeout=120):
    result = subprocess.run(argv, cwd=cwd, env=env, capture_output=True, timeout=timeout)
    logfile = cwd / f"{name}.log"
    logfile.write_bytes(result.stdout + result.stderr)
    require(result.returncode, 0, str(logfile))
    return result.stdout.decode("utf-8").strip()


def compile_pi(args):
    root = args.output.resolve()
    root.mkdir(parents=True)
    install = root / "install"
    install.mkdir()
    require(file_hash(args.source), PI_SOURCE_SHA, "source archive")
    with tarfile.open(args.source) as source:
        def freeze(name, output):
            data = source.extractfile(SOURCE_PREFIX + name).read()
            output.parent.mkdir(parents=True, exist_ok=True)
            output.write_bytes(data)
            return sha256(data).hexdigest()

        release_recipe = source.extractfile("pi-1.6.1/scripts/build-binaries.sh").read()
        source_lock = source.extractfile("pi-1.6.1/package-lock.json").read()
        require(sha256(source_lock).hexdigest(), PI_SOURCE_LOCK_SHA, "§125 source lock")
        for name in ("package.json", "package-lock.json"):
            freeze(f"install-lock/{name}", install / name)
        require(file_hash(install / "package-lock.json"), PRODUCT_LOCK, "release install lock")

        node = Path(shutil.which("node")).resolve()
        npm = next(path for path in (node.parent / "node_modules/npm/bin/npm-cli.js",
                                     node.parent.parent / "lib/node_modules/npm/bin/npm-cli.js")
                   if path.is_file())
        home = root / "home"
        home.mkdir()
        user_config = root / "empty-user-npmrc"
        global_config = root / "empty-global-npmrc"
        user_config.touch()
        global_config.touch()
        env = runtime_environment() | {"HOME": str(home), "USERPROFILE": str(home)}
        require(call([node, "--version"], root, env, "node-version"), NODE_VERSION, "§125 Node")
        bun = args.bun.resolve()
        require(call([bun, "--revision"], root, env, "bun-revision"), BUN_REVISION, "§125 Bun")
        npm_args = [node, npm, "ci", "--ignore-scripts", "--offline", "--no-audit", "--no-fund",
                    "--cache", args.npm_cache.resolve(), "--userconfig", user_config,
                    "--globalconfig", global_config, "--registry", "https://registry.npmjs.org"]
        call(npm_args, install, env, "npm-ci")
        _, npm_cli = verify_product(args.product, install)
        pkg = install / PACKAGE
        installed_files = dict(npm_cli)
        with tarfile.open(args.product) as published:
            for name in (ENTRY, "dist/bun/runtime-setup.js", "dist/bun/sandbox-env-setup.js", "dist/cli.js", "dist/config.js"):
                expected = sha256(published.extractfile(f"package/{name}").read()).hexdigest()
                require(file_hash(pkg / name), expected, name)
                installed_files[name] = expected
        ai = install / "node_modules/@earendil-works/pi-ai"
        ai_files = {}
        with tarfile.open(args.ai) as published:
            for name in REGISTRARS:
                expected = sha256(published.extractfile(f"package/{name}").read()).hexdigest()
                require(file_hash(ai / name), expected, name)
                ai_files[name] = expected
        worker_files = {name: freeze(name, pkg / name) for name in WORKERS + WORKER_DEPS}

    is_windows = platform.system() == "Windows"
    require(platform.machine().lower() in {"x86_64", "amd64"}, True, "x64 host")
    target = f"bun-{'windows' if is_windows else 'linux'}-x64-baseline"
    exe = "pi.exe" if is_windows else "pi"
    release = root / "release"
    binary_only = root / "binary-only"
    release.mkdir()
    binary_only.mkdir()
    binary = release / exe
    for token in (*COMPILER_FLAGS, ENTRY, *WORKERS):
        require(token.encode() in release_recipe, True, f"upstream recipe includes {token}")
    command = [bun, "build", *COMPILER_FLAGS, f"--target={target}", f"--metafile={root / 'bundle-graph.json'}",
               f"./{ENTRY}", *(f"./{name}" for name in WORKERS), "--outfile", binary]
    if args.bun_target:
        pinned_target = args.bun_target.resolve()
        require(call([pinned_target, "--revision"], root, env, "target-bun-revision"),
                BUN_REVISION, "§125 target Bun")
        command.insert(2, f"--compile-executable-path={pinned_target}")
    call(command, pkg, env, "build")
    shutil.copyfile(pkg / "build.log", root / "build.log")
    shutil.copy2(binary, binary_only / exe)
    for name in ("package.json", "README.md", "CHANGELOG.md"):
        shutil.copyfile(pkg / name, release / name)
    for src, name in (("dist/modes/interactive/theme", "theme"), ("dist/modes/interactive/assets", "assets"),
                      ("dist/core/export-html", "export-html"), ("docs", "docs"), ("examples", "examples")):
        shutil.copytree(pkg / src, release / name)
    shutil.copyfile(install / "node_modules/@silvia-odwyer/photon-node/photon_rs_bg.wasm",
                    release / "photon_rs_bg.wasm")
    tui = install / "node_modules/@earendil-works/pi-tui"
    native = f"native/{'win32' if is_windows else 'linux'}/prebuilds"
    folder = f"{native}/{'win32' if is_windows else 'linux'}-x64"
    shutil.copytree(tui / folder, release / folder)
    write(root / "programs.json", {
        "piRevision": PI_REVISION, "sourceArchiveSha256": PI_SOURCE_SHA, "sourceLockSha256": PI_SOURCE_LOCK_SHA,
        "releaseRecipeSha256": sha256(release_recipe).hexdigest(),
        "npmLockSha256": PRODUCT_LOCK, "npmArchiveSha256": file_hash(args.product), "npmFiles": installed_files,
        "aiArchiveSha256": file_hash(args.ai), "aiFiles": ai_files, "sourceWorkers": worker_files,
        "node": {"version": NODE_VERSION, "sha256": file_hash(node)},
        "bun": {"revision": BUN_REVISION, "sha256": file_hash(bun),
                "targetRuntimeSha256": file_hash(args.bun_target) if args.bun_target else None},
        "target": target, "installCommand": list(map(str, npm_args)), "buildCommand": list(map(str, command)),
        "buildGraphSha256": file_hash(root / "bundle-graph.json"),
        "release": {p.relative_to(release).as_posix(): file_hash(p) for p in sorted(release.rglob("*")) if p.is_file()},
        "binary": {"name": exe, "sha256": file_hash(binary)},
    })


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", required=True, type=Path)
    parser.add_argument("--product", required=True, type=Path)
    parser.add_argument("--ai", required=True, type=Path)
    parser.add_argument("--bun", required=True, type=Path)
    parser.add_argument("--bun-target", type=Path)
    parser.add_argument("--npm-cache", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    compile_pi(parser.parse_args())
