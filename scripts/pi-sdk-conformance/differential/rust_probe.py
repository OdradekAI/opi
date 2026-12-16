"""Build a standalone Rust observer from the exact libraries reported by Cargo."""

import json
import os
import subprocess
from pathlib import Path

from common import REPO_ROOT, file_hash, runtime_environment


def build_probe(
    log: Path, output: Path, *, source: Path, release: bool = False,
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
