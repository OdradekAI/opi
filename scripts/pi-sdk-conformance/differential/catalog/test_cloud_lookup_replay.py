import json
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from catalog.replay_cloud_lookup import TEST, parse_log


def log(*, red=False, pi=True, case="fixture"):
    row = {"case": case, "rust": {}, "pi": {} if pi else None}
    output = f"test {TEST} ... CLOUD_LOOKUP_PAIR {json.dumps(row)}\n"
    if red:
        return output + f"Rust {case}: expected ready, got missing\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;"
    return output + "test result: ok. 1 passed; 0 failed; 0 ignored;"


class CloudLookupReceiptTests(unittest.TestCase):
    def test_green_and_red_preserve_the_observed_case(self):
        _, green = parse_log(log(), ["fixture"], False)
        _, red = parse_log(log(red=True), ["fixture"], True)
        self.assertEqual(green, [])
        self.assertEqual(red, ["fixture"])

    def test_rejects_zero_execution_and_wrong_case(self):
        with self.assertRaisesRegex(ValueError, "executed test"):
            parse_log(log().replace("1 passed", "0 passed"), ["fixture"], False)
        with self.assertRaisesRegex(ValueError, "observed scenarios"):
            parse_log(log(case="other"), ["fixture"], False)

    def test_rejects_unpaired_run_and_pi_baseline_failure(self):
        with self.assertRaisesRegex(ValueError, "paired observations"):
            parse_log(log(pi=False), ["fixture"], False)
        with self.assertRaisesRegex(ValueError, "pinned Pi expectation"):
            parse_log(log(red=True) + "\nPi fixture: expected ready, got missing", ["fixture"], True)
