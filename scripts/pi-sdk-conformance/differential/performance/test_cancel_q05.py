"""Guard the Q05 cancellation thresholds and the paired trace validator."""

import copy
import json
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from performance.measure_cancel_q05 import FAUX, POLICY, WIRE, expected_trace, score_pairs, validate_batch


class CancellationQ05Test(unittest.TestCase):
    def setUp(self):
        self.policy = json.loads(POLICY.read_text(encoding="utf-8"))
        self.policy.update(paired_batches=30, requests_per_batch=1000, bootstrap_resamples=30)

    def pairs(self, pi, rust):
        return [{"pi": {"latencies_ns": [pi] * 1000, "release_before_terminal": 0, "release_before_result": 0},
                 "rust": {"latencies_ns": [rust] * 1000, "release_before_terminal": 0, "release_before_result": 0}}
                for _ in range(30)]

    def test_absolute_floor_and_pi_relative_term(self):
        self.assertTrue(score_pairs(self.pairs(6_000, 100_000_000), self.policy)["pass"])
        self.assertFalse(score_pairs(self.pairs(6_000, 100_000_001), self.policy)["pass"])
        score = score_pairs(self.pairs(200_000_000, 215_000_000), self.policy)
        self.assertEqual(round(score["p99_limit_ns"]), 220_000_000)
        self.assertTrue(score["pass"])

    def test_one_slow_release_fails_even_when_p99_passes(self):
        rows = self.pairs(10_000, 20_000)
        rows[0]["rust"]["latencies_ns"][0] = 1_000_000_001
        score = score_pairs(rows, self.policy)
        self.assertEqual(score["pooled_p99_ns"]["rust"], 20_000)
        self.assertFalse(score["pass"])

    def test_incomplete_batches_and_sub_resolution_samples_fail(self):
        rows = self.pairs(10_000, 20_000)
        with self.assertRaisesRegex(ValueError, "30 pairs"):
            score_pairs(rows[:-1], self.policy)
        rows[0]["rust"]["latencies_ns"].pop()
        with self.assertRaisesRegex(ValueError, "incomplete"):
            score_pairs(rows, self.policy)
        raw = {"latencies_ns": [99], "release_before_terminal": 1, "release_before_result": 1, "traces": []}
        with self.assertRaisesRegex(ValueError, "clock resolution"):
            validate_batch(raw, self.policy, FAUX, "rust", 1, False, 1)
        raw.update(latencies_ns=[1000], release_before_terminal=0)
        with self.assertRaisesRegex(ValueError, "timer release before error"):
            validate_batch(raw, self.policy, FAUX, "rust", 1, False, 1)

    def test_wire_requires_requested_body_and_text_end_before_abort(self):
        raw = {"latencies_ns": [200_000], "release_before_terminal": 0, "release_before_result": 0,
               "traces": [expected_trace(self.policy, WIRE, "pi")]}
        validate_batch(raw, self.policy, WIRE, "pi", 1, True, 1)
        missing_event = copy.deepcopy(raw)
        missing_event["traces"][0]["events"].pop(3)
        with self.assertRaisesRegex(ValueError, "events"):
            validate_batch(missing_event, self.policy, WIRE, "pi", 1, True, 1)
        raw["traces"][0]["wire"]["body"]["stream"] = False
        with self.assertRaisesRegex(ValueError, "request"):
            validate_batch(raw, self.policy, WIRE, "pi", 1, True, 1)


if __name__ == "__main__":
    unittest.main()
