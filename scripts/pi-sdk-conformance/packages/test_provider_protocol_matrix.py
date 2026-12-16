import json
import os
import sys
import tempfile
import unittest
from unittest.mock import patch
from pathlib import Path
import tomllib

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from packages import run_provider_protocol_matrix as matrix
from packages import run_shared_owner_pairs as pairs


class ProviderProtocolMatrixTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.manifest = tomllib.loads(
            Path("crates/opi-ai/Cargo.toml").read_text(encoding="utf-8")
        )

    def test_feature_checks_never_claim_pi_evidence(self):
        for runner in (matrix, pairs):
            with self.subTest(runner=runner.__name__), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                output = root / "report.json"
                args = [runner.__file__, "--mode", "native", "--scratch", str(root / "work"),
                        "--target-dir", str(root / "target"), "--evidence-output", str(output)]
                with (patch.object(sys, "argv", args), patch.object(runner.shared, "validate_paths"),
                      patch.object(runner.package_slice, "controlled_environment", return_value={}),
                      patch.object(runner, "run_step", return_value=(0, "")),
                      patch.object(runner, "native_profiles", return_value={"verdict": "PASS"})):
                    self.assertEqual(runner.main(), 0)
                self.assertEqual(json.loads(output.read_bytes())["frozen_pi"], {"status": "not-run"})

    def test_matrix_step_preserves_failure_output_and_exit_code(self):
        for runner in (matrix, pairs):
            with self.subTest(runner=runner.__name__), tempfile.TemporaryDirectory() as tmp:
                receipt = {"scratch": tmp, "steps": []}
                command = [sys.executable, "-c", "import sys; print('out'); print('err', file=sys.stderr); sys.exit(7)"]
                code, stdout = runner.run_step(receipt, "probe", command, Path(tmp), dict(os.environ))
                self.assertEqual((code, stdout), (7, "out\n"))
                step, = receipt["steps"]
                self.assertEqual(step["exit"], 7)
                self.assertEqual(Path(step["stderr"]["path"]).read_bytes(), b"err\n")
                self.assertEqual(Path(step["stdout"]["path"]).read_bytes(), b"out\n")

    def test_pair_matrix_is_exhaustive_and_deterministic(self):
        pairs = matrix.provider_pairs()
        self.assertEqual(len(pairs), 55)
        self.assertEqual(len({tuple(pair) for pair in pairs}), 55)
        self.assertTrue(all(left < right for left, right in pairs))
        self.assertEqual(len(matrix.profiles()), 57)

    def test_provider_closure_keeps_transitive_owners(self):
        vertex = matrix.feature_closure(self.manifest, {"provider-vertex"})
        self.assertTrue({"provider-vertex", "provider-gemini", "cloud-auth", "http-transport", "tls-backend"}.issubset(vertex))
        codex = matrix.feature_closure(self.manifest, {"provider-openai-codex-responses"})
        self.assertTrue({"provider-openai-codex-responses", "websocket-compression", "http-transport", "tls-backend"}.issubset(codex))

    def test_high_order_profile_contains_support_owners(self):
        features = set(matrix.HIGH_ORDER["all-provider-owners-plus-support"])
        self.assertTrue(set(matrix.PROVIDERS).issubset(features))
        self.assertTrue({"catalog-bundled", "oauth-store", "telemetry-tracing"}.issubset(features))


if __name__ == "__main__":
    unittest.main()
