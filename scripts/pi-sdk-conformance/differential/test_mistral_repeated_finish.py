import json
import unittest
from common import FIXTURE_DIR
from compare_mistral_repeated_finish import start_differences


class MistralRepeatedFinishDifferentialTests(unittest.TestCase):
    evidence = FIXTURE_DIR / "phase7-mistral-repeated-finish-differential.json"

    def test_frozen_pi_and_rust_traces_pass(self):
        value = json.loads(self.evidence.read_text(encoding="utf-8"))
        self.assertEqual(value["status"], "PASS")
        self.assertEqual(value["revision"], "f9a26365568127461c47a07a37dcb42c140a3ac5")
        self.assertEqual(len(value["pi_runs"]), 3)
        self.assertEqual(len(value["rust_runs"]), 3)

    def test_start_difference_comes_from_observations(self):
        value = json.loads(self.evidence.read_text(encoding="utf-8"))
        upstream = value["pi_runs"][0]["trace"]
        candidate = value["rust_runs"][0]["trace"]
        self.assertEqual(len(start_differences(upstream, candidate)), 1)
        self.assertEqual(start_differences(upstream, upstream), [])


if __name__ == "__main__":
    unittest.main()
