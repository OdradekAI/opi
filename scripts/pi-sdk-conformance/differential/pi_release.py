"""Verify the published Pi 1.6.1 packages and their matching source archive."""

import subprocess
import tarfile
from pathlib import Path

if __package__:
    from .common import REPO_ROOT, file_hash, require
else:
    from common import REPO_ROOT, file_hash, require


PI_VERSION = "1.6.1"
PI_REVISION = "ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe"
PI_SOURCE_SHA = "08f759f810cfb61cb7d6cdea12774272d3a567b79acb57cec47c2967634e5b8d"
PI_LOCK_SHA = "b135741259b166b6830e10a68afbc2e46d3fa7cd40149e4cdad324c126751d7c"
PI_SOURCE_LOCK_SHA = "f05391f49b31146692ff2ac76239d78a52fe72d0d694a1624e8580a6ea8fec41"


def verify_pi_install(install):
    """Bind the imported package trees to the four previously frozen tarballs."""
    expected = {
        "pi-agent-core": "cf6fea7baf3526d8ea47d8538cd596be5b49d82e46ce9f7228b815230ffdcfd0",
        "pi-ai": "192c407bd69c06358c68519aa6290adc8362b132bee9117480c7604456d5073b",
        "pi-schema": "b3409305a532c0b2b69617befb197126d75d489310dfcc9c6e4d1da929a50476",
        "pi-telemetry": "38b6517629455dd964c745ad5685460d207ba1da695ee9bef9b76106f4d8fe17",
    }
    for name, digest in expected.items():
        archive = install / f"earendil-works-{name}-1.6.1.tgz"
        if file_hash(archive) != digest:
            raise ValueError(f"Pi {name} archive differs from the frozen 1.6.1 package")
        package = install / "node_modules" / "@earendil-works" / name
        with tarfile.open(archive, "r:gz") as sealed:
            for item in sealed:
                if not item.isreg():
                    continue
                relative = Path(item.name).relative_to("package")
                if relative.is_absolute() or ".." in relative.parts:
                    raise ValueError("invalid Pi package member")
                with sealed.extractfile(item) as contents:
                    if (package / relative).read_bytes() != contents.read():
                        raise ValueError(f"installed Pi {name} differs from its package at {relative}")
    return file_hash(install / "package-lock.json")


def verify_baseline(snapshot, sources, dist):
    require(snapshot.name, f"pi-{PI_VERSION}", "snapshot directory")
    install = snapshot.parent
    require(verify_pi_install(install), PI_LOCK_SHA, "published lock")
    require(file_hash(snapshot / "package-lock.json"), PI_SOURCE_LOCK_SHA, "source lock")
    source = install / "pi-1.6.1-source.tar.gz"
    require(file_hash(source), PI_SOURCE_SHA, "source archive")
    source_digests = {}
    with tarfile.open(source) as archive:
        for relative in sources:
            with archive.extractfile(f"pi-1.6.1/{relative}") as archived:
                expected = archived.read()
            for root in (snapshot, REPO_ROOT / ".pi/pi-1.6.1"):
                require((root / relative).read_bytes() == expected, True, f"source {root / relative}")
            source_digests[relative] = file_hash(snapshot / relative)
    dist_digests = {}
    for package, entry in dist:
        relative = f"packages/{package}/dist/{entry}"
        staged = snapshot / relative
        installed = install / "node_modules/@earendil-works" / f"pi-{package}/dist/{entry}"
        require(staged.read_bytes() == installed.read_bytes(), True, relative)
        dist_digests[relative] = file_hash(staged)
    return {
        "kind": "published-release", "version": PI_VERSION,
        "revision": PI_REVISION, "snapshot": str(snapshot), "source_archive_sha256": PI_SOURCE_SHA,
        "source_lock_sha256": PI_SOURCE_LOCK_SHA, "published_lock_sha256": PI_LOCK_SHA,
        "sources": source_digests, "dist": dist_digests,
        "node": subprocess.check_output(["node", "--version"], text=True).strip(),
    }
