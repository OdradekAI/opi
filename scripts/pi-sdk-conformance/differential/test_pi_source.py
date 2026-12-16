"""Check Pi source identity and local Node resolution without npm or Cargo."""

import argparse
from contextlib import redirect_stderr
import io
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import pi_source as pi


def save(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


class SourceBuildTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.source = Path(temp.name) / "any-directory"
        self.root = Path(temp.name) / "prepared"
        for name in ("package.json", "tsconfig.base.json"):
            save(self.source / name, "{}")
        save(self.source / "package-lock.json", '{"packages": {}}')
        save(self.source / pi.CATALOG_PIN, json.dumps({"revision": "sha256-" + "a" * 64}))
        for package in pi.PACKAGES:
            path = self.source / "packages" / package
            save(path / "package.json", json.dumps({"name": pi.package_name(package), "version": "3.4.5"}))
            save(path / "tsconfig.build.json", "{}")
            save(path / "src/index.ts", "export {}")
        for script in ("model-data", "hydrate-model-catalog"):
            save(self.source / f"packages/ai/scripts/{script}.ts", "")
        shutil.copytree(self.source, self.root)
        for package in pi.PACKAGES:
            save(self.root / "packages" / package / "dist/index.js", "export {}")

    def test_agent_materials_are_explicit_and_exclusive(self):
        for target in (["release"], ["--snapshot", "release"], ["--source-build", "build"]):
            args = pi.agent_arguments(argparse.ArgumentParser(), [*target, "cargo.jsonl", "result"])
            self.assertEqual((args.cargo_log, args.output), (Path("cargo.jsonl"), Path("result")))
            if target[0] == "--source-build":
                self.assertEqual(args.source_build, Path("build"))
                self.assertIsNone(args.snapshot)
            else:
                self.assertIsNone(args.source_build)
                self.assertEqual(args.snapshot, Path("release"))
        for bad in ([], ["release", "--source-build", "build"], ["--source-build", "build", "--snapshot", "release"]):
            with self.subTest(args=bad), redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as error:
                pi.agent_arguments(argparse.ArgumentParser(), [*bad, "cargo.jsonl", "result"])
            self.assertEqual(error.exception.code, 2)

    def test_agent_case_order_and_invalid_requests(self):
        cases = {"first": [1, 2], "second": [3], "last": [4]}
        selected = pi.selected_cases(cases, ["last", "first"])
        self.assertEqual(list(selected), ["first", "last"])
        self.assertEqual(selected["first"], [1, 2])
        self.assertEqual(pi.selected_cases(cases, None), cases)
        for names in ([], ["last", "last"], ["missing"]):
            with self.subTest(names=names), self.assertRaises(ValueError):
                pi.selected_cases(cases, names)

    def test_agent_source_never_reads_release_and_detects_a_rebuilt_target(self):
        args = pi.agent_arguments(argparse.ArgumentParser(), ["--source-build", str(self.root), "cargo", "out"])
        original = {"kind": "local-source", "dist_sha256": "first"}
        changed = {**original, "dist_sha256": "second"}
        with patch.object(pi, "verify_build", side_effect=[original, changed]), patch("pi_release.verify_baseline") as release:
            install, baseline = pi.agent_target(args, (), ())
            with self.assertRaisesRegex(ValueError, "changed"):
                pi.check_agent_target(install, baseline)
            release.assert_not_called()

    def test_agent_cases_do_not_change_unrelated_release_only_runners(self):
        for name in ("providers/replay_bedrock_native.py", "streaming/replay_streaming_json_changes.py",
                     "providers/replay_vertex_credentials.py"):
            with self.subTest(runner=name):
                script = Path(pi.__file__).parent / name
                result = subprocess.run([sys.executable, str(script), "--help"], capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertNotIn("--source-build", result.stdout)

    def test_source_and_output_drift(self):
        # npm junctions are platform-specific. Use real input and output bytes.
        with patch.object(Path, "samefile", return_value=True):
            record = pi.identify(self.source) | {"dist_sha256": pi.build_digest(self.root)}
            save(self.root / "pi-source.json", json.dumps(record))
            result = pi.verify_build(self.root)
            self.assertEqual(result["version"], "3.4.5")
            self.assertIsNone(result["revision"])
            for path in (self.root / "packages/ai/dist/index.js", self.source / "packages/agent/src/index.ts",
                         self.root / "package-lock.json"):
                before = path.read_bytes()
                path.write_bytes(before + b" ")
                with self.assertRaisesRegex(ValueError, "changed"):
                    pi.verify_build(self.root)
                path.write_bytes(before)

    def test_snapshot_requires_the_actual_package_and_imports(self):
        entry = "packages/ai/dist/index.js"
        runtime = pi.ai_runtime(self.root, (entry,))
        self.assertEqual(runtime["entries"], {entry: pi.file_hash(self.root / entry)})
        self.assertIsNone(runtime["revision"])
        with self.assertRaises(FileNotFoundError):
            pi.ai_runtime(self.root, ("packages/ai/dist/missing.js",))
        save(self.root / "packages/ai/package.json", '{"name":"another-package","version":"3.4.5"}')
        with self.assertRaisesRegex(ValueError, "Pi AI package"):
            pi.ai_runtime(self.root, (entry,))

    def test_bad_build_cannot_fall_back_to_a_snapshot(self):
        record = pi.identify(self.source) | {"dist_sha256": "invalid"}
        save(self.root / "pi-source.json", json.dumps(record))
        with patch.object(Path, "samefile", return_value=True), self.assertRaisesRegex(ValueError, "changed"):
            pi.ai_runtime(self.root, ("packages/ai/dist/index.js",))

    def test_dirty_checkout_does_not_claim_head(self):
        (self.source / ".git").mkdir()
        with patch.object(pi.subprocess, "check_output", side_effect=[b"", "a" * 40, b" M file"]):
            self.assertEqual(pi.identify(self.source)["revision"], "a" * 40)
            self.assertIsNone(pi.identify(self.source)["revision"])

    def test_loader_checks_name_version_and_local_install(self):
        package = self.root / "node_modules/@earendil-works/pi-ai"
        save(package / "index.mjs", "export const identity = 'selected';")
        loader = Path(pi.__file__).with_name("tools") / "pi_runtime.mjs"
        script = """
            const { piPackage } = await import(process.argv[1]);
            const load = piPackage(process.argv[2], "3.4.5", "@earendil-works/pi-ai");
            console.log((await load()).identity);
        """

        def run(root):
            return subprocess.run(["node", "--experimental-import-meta-resolve", "--input-type=module",
                                   "-e", script, loader.as_uri(), str(root)], capture_output=True, text=True,
                                  env=pi.runtime_environment(), timeout=15)

        for name, version in (("other", "3.4.5"), (pi.package_name("ai"), "1.6.1"), (pi.package_name("ai"), "3.4.5")):
            save(package / "package.json", json.dumps({"name": name, "version": version, "exports": "./index.mjs"}))
            result = run(self.root)
            if name == pi.package_name("ai") and version == "3.4.5":
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.strip(), "selected")
            else:
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Expected @earendil-works/pi-ai@3.4.5", result.stderr)
        child = self.root / "child"
        child.mkdir()
        self.assertNotEqual(run(child).returncode, 0, "must not resolve packages from a parent installation")

    def test_different_package_versions_are_rejected(self):
        save(self.source / "packages/agent/package.json",
             json.dumps({"name": pi.package_name("agent"), "version": "4.0.0"}))
        with self.assertRaisesRegex(ValueError, "mixed Pi versions"):
            pi.identify(self.source)

    def test_wrong_catalog_stops_before_npm(self):
        catalog = self.root / "wrong.json"
        save(catalog, "{}")
        with patch.object(pi.subprocess, "run") as run, self.assertRaisesRegex(ValueError, "catalog differs"):
            pi.prepare(self.source, self.root / "fresh", catalog)
        run.assert_not_called()

    def test_legacy_release_verifier_remains_pinned(self):
        from lifecycle.replay_telemetry import verify_baseline

        with self.assertRaisesRegex(ValueError, "snapshot directory"):
            verify_baseline(self.source, (), ())


if __name__ == "__main__":
    unittest.main()
