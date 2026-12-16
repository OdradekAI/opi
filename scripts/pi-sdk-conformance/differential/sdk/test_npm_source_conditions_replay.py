import json
import tempfile
import unittest
from pathlib import Path
import sys

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from sdk.replay_npm_source_conditions import (
    ENTRIES,
    TSC_ERRORS,
    TYPES,
    bind_cargo_libraries,
    compare_pi,
    compare_runtime,
    compare_types,
    specifier,
)


class NpmSourceReplayTests(unittest.TestCase):
    def test_selected_missing_node_target_is_not_a_loaded_module(self):
        root = Path.cwd()
        name = specifier("schema", ".")
        target = root / "node_modules" / name / "src/index.ts"
        phases = [
            {"phase": "resolve", "target": str(target), "present": False},
            {"phase": "import", "error": {"code": "ERR_MODULE_NOT_FOUND", "message": f"Cannot find {target}"}},
        ]

        def check():
            raw = {"exit_code": 0, "stdout": json.dumps({"specifier": name, "phases": phases})}
            return compare_runtime(raw, root, "node", "npm-source", "schema", ".", "index")

        self.assertEqual(check()["failed_at"], "import")
        phases.append({"phase": "first-call", "value": True})
        with self.assertRaisesRegex(ValueError, "phases"):
            check()
        phases.pop()
        phases[0]["present"] = True
        with self.assertRaisesRegex(ValueError, "target presence"):
            check()

    def test_typescript_fallback_requires_failed_source_lookup_and_type_errors(self):
        root = Path.cwd()
        blocks = []
        for package, subpath, stem in ENTRIES:
            name = specifier(package, subpath)
            target = (root / "node_modules" / specifier(package, ".") / f"dist/{stem}.d.ts").as_posix()
            blocks.extend([
                f"======== Resolving module '{name}' from 'consumer.mts'. ========",
                "Matched 'exports' condition 'source'.",
                "Failed to resolve under condition 'source'.",
                "Matched 'exports' condition 'types'.",
                f"======== Module name '{name}' was successfully resolved to '{target}'. ========",
            ])
        markers = [line + 2 for line, text in enumerate(TYPES.read_text(encoding="utf-8").splitlines())
                   if text.startswith("// @ts-expect-error")]
        errors = [f"invalid.mts({line},1): error TS{code}: mismatch"
                  for line, code in zip(markers, TSC_ERRORS, strict=True)]
        invalid = {"exit_code": 1, "stdout": "\n".join(errors), "stderr": ""}
        valid = {"exit_code": 0, "stdout": "\n".join(blocks)}

        self.assertTrue(all(row["source_fallback"] for row in compare_types(valid, invalid, root, "npm-source").values()))
        with self.assertRaisesRegex(ValueError, "source failure"):
            compare_types(valid | {"stdout": valid["stdout"].replace(
                "Failed to resolve under condition 'source'.", "", 1)}, invalid, root, "npm-source")
        with self.assertRaisesRegex(ValueError, "five consumer type errors"):
            compare_types(valid, invalid | {"stdout": "\n".join(errors[:-1])}, root, "npm-source")

    def test_cargo_link_input_uses_its_profile_despite_overwritten_top_level_rlib(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            alias = root / "libopi_ai.rlib"
            deps = root / "deps"
            deps.mkdir()
            alias.write_bytes(b"later default build")
            metadata = deps / "libopi_ai-minimal.rmeta"
            library = metadata.with_suffix(".rlib")
            library.write_bytes(b"earlier minimal build")
            cargo_log = root / "original.jsonl"
            cargo_log.write_text(json.dumps({
                "reason": "compiler-artifact", "target": {"name": "opi_ai"},
                "filenames": [str(alias), str(metadata)],
            }), encoding="utf-8")
            linked = root / "linked.jsonl"
            bind_cargo_libraries(cargo_log, linked)
            self.assertEqual(json.loads(linked.read_text(encoding="utf-8"))["filenames"], [str(library)])
            library.unlink()
            with self.assertRaisesRegex(ValueError, "feature-specific library exists"):
                bind_cargo_libraries(cargo_log, linked)

    def test_replay_requires_the_explicit_source_and_workspace_controls(self):
        with self.assertRaisesRegex(ValueError, "Pi run conditions"):
            compare_pi({"npm-default": {}}, Path.cwd())


if __name__ == "__main__":
    unittest.main()
