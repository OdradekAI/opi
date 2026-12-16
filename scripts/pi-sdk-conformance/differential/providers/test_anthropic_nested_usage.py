import json
import sys
import tempfile
import unittest
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from providers.compare_anthropic_nested_usage import compare


class NestedAnthropicUsageTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.pi = Path(directory.name) / "pi.stdout"
        self.rust = Path(directory.name) / "rust.stdout"
        pi, rust = [], []
        for ending in ("success", "wire-error"):
            common = {"usage": [100, 20, 0, 200, 75, 6], "raw_stop": "end_turn"}
            result = dict(common, stop="stop" if ending == "success" else "error", cost={"total": 0.00079})
            for route in ("simple", "direct"):
                pi.append(dict(route=route, ending=ending, result=result, source_result=result))
            rust.append(dict(ending=ending, result=dict(common, stop="stop", cost=0.0)))
        self.pi.write_text(json.dumps({"cases": pi}), encoding="utf-8")
        self.rust.write_text(json.dumps({"cases": rust}), encoding="utf-8")

    def test_wrong_nested_usage_is_rejected(self):
        data = json.loads(self.rust.read_bytes())
        data["cases"][1]["result"]["usage"][0] += 1
        self.rust.write_text(json.dumps(data), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "Rust nested usage"):
            compare(self.pi, self.rust)

    def test_nested_trace_matches(self):
        result = compare(self.pi, self.rust)
        self.assertEqual(result["status"], "PASS_WITH_LOW_LEVEL_COST_SCOPE")

    def test_cost_scope_is_explicit(self):
        result = compare(self.pi, self.rust)
        self.assertEqual(result["pi_cost_total"], 0.00079)
        self.assertEqual(result["rust_low_level_cost_total"], 0.0)
        self.assertEqual(len(result["differences"]), 2)


if __name__ == "__main__":
    unittest.main()
