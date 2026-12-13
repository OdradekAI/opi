import copy
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from common import REPO_ROOT
from replay_telemetry import FIRST_CHUNK, RESULT_ATTRIBUTES, compare_memory, validate_model_error


class TelemetryReplayTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        path = REPO_ROOT / "docs/iterations/opi-agent-pi-1-6-1/evidence/telemetry-paired.json"
        cls.evidence = json.loads(path.read_text(encoding="utf-8"))["observations"]

    def test_recorded_model_error_pairs(self):
        for case, pair in self.evidence["model_error"].items():
            for runtime, trace in pair.items():
                with self.subTest(case=case, runtime=runtime):
                    validate_model_error(trace, runtime, case)

    def test_rejects_lost_business_error_diagnostic_or_cleanup(self):
        for case in (FIRST_CHUNK, RESULT_ATTRIBUTES):
            trace = self.evidence["model_error"][case]["rust"]
            for key, value in (
                ("public", {**trace["public"], "partial_text": ""}),
                ("fault", {**trace["fault"], "host_errors": []}),
                ("span_backend_dropped", False),
            ):
                with self.subTest(case=case, key=key):
                    with self.assertRaises(ValueError):
                        validate_model_error({**trace, key: value}, "rust", case)

    def test_model_result_attribute_fault_reports_unsettled_span(self):
        trace = copy.deepcopy(self.evidence["model_error"][RESULT_ATTRIBUTES]["pi"])
        trace["request_spans"][0]["settled"] = True
        with self.assertRaisesRegex(ValueError, "request span"):
            validate_model_error(trace, "pi", RESULT_ATTRIBUTES)

    def test_memory_compare_requires_retained_links_and_exact_text(self):
        pair = self.evidence["memory"]
        compare_memory(pair["pi"], pair["rust"])
        for section, key, change in (("propagation", "links", []), ("render", "receiver_only", "")):
            with self.subTest(section=section, field=key):
                bad = {**pair["rust"], section: {**pair["rust"][section], key: change}}
                with self.assertRaises(ValueError):
                    compare_memory(pair["pi"], bad)

    def test_cli_rejects_the_legacy_snapshot(self):
        script = Path(__file__).with_name("replay_telemetry.py")
        with tempfile.TemporaryDirectory() as directory:
            snapshot = Path(directory) / "pi-1.5.0"
            snapshot.mkdir()
            output = Path(directory) / "receipt.json"
            completed = subprocess.run(
                [sys.executable, "-B", str(script), "model-error", "--snapshot", str(snapshot),
                 "--rust-driver", sys.executable, "--output", str(output)],
                cwd=REPO_ROOT, capture_output=True, text=True, timeout=15, check=False,
            )
            self.assertNotEqual(completed.returncode, 0)
            self.assertIn("snapshot directory", completed.stderr)
            self.assertFalse(output.exists())


if __name__ == "__main__":
    unittest.main()
