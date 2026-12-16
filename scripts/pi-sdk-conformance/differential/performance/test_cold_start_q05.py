import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from performance.measure_cold_start_q05 import POLICY, check_result, read_json, score


def pair(pi_ns, rust_ns, pi_rss, rust_rss):
    def sample(latency, rss):
        return {"process": {"start_ns": 1000, "first_result_ns": 1000 + latency, "peak_rss_kib": rss}}

    return {"pi": sample(pi_ns, pi_rss), "rust": sample(rust_ns, rust_rss)}


class ColdStartQ05Tests(unittest.TestCase):
    def setUp(self):
        self.policy = read_json(POLICY) | {"bootstrap_resamples": 400}

    def test_statistic_is_ratio_of_medians_and_ratio_of_process_peaks(self):
        rows = [pair(100, 100, 90, 99), pair(150, 150, 100, 110), pair(900, 300, 120, 132)]
        actual = score(rows, self.policy)
        self.assertEqual(actual["startup_ns"]["ratio"], 1.0)
        self.assertEqual(actual["peak_rss_kib"]["ratio"], 1.1)
        self.assertEqual(actual["peak_rss_kib"]["upper_95"], 1.1)
        self.assertTrue(actual["peak_rss_kib"]["pass"])

    def test_resamples_preserve_pairs(self):
        rows = [pair(100, 95, 100, 95), pair(200, 190, 200, 190), pair(1000, 950, 1000, 950)]
        for metric in score(rows, self.policy).values():
            self.assertEqual(metric["upper_95"], 0.95)
            self.assertTrue(metric["pass"])

    def test_one_process_with_high_rss_cannot_hide_behind_startup_or_median_rss(self):
        rows = [pair(100, 50, 100, 80)] * 31 + [pair(100, 50, 100, 140)]
        actual = score(rows, self.policy)
        self.assertTrue(actual["startup_ns"]["pass"])
        self.assertEqual(actual["peak_rss_kib"]["rust"], 140)
        self.assertFalse(actual["peak_rss_kib"]["pass"])

    def test_wrong_first_result_rejected_before_timing_can_pass(self):
        expected = self.policy["configurations"]["minimum"]
        answer = {"configuration": "minimum", "providers": ["faux"], "reply": expected | {
            "text": "wrong", "stop": "stop",
        }}
        with self.assertRaisesRegex(ValueError, "first local completion"):
            check_result({"answer": answer}, "minimum", expected, {"text": "valid"}, "pi")


if __name__ == "__main__":
    unittest.main()
