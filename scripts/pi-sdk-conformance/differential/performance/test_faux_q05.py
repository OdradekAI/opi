"""Checks for the frozen Faux Q05 scorer and its untimed comparison."""

import json
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from performance.measure_faux_q05 import (
    POLICY, expected_trace, nearest_rank, score_pairs, validate_batch, workload,
)


class FauxQ05Test(unittest.TestCase):
    def setUp(self):
        self.policy = json.loads(POLICY.read_text(encoding="utf-8"))
        self.policy["bootstrap_resamples"] = 100

    def test_fixed_output_and_full_consumer_trace(self):
        fixture = workload(self.policy)
        complete = expected_trace(fixture, "complete")
        stream = expected_trace(fixture, "stream")
        self.assertEqual(complete["events"], [])
        self.assertEqual(stream["result"], complete["result"])
        deltas = [event[2] for event in stream["events"] if event[0] == "text_delta"]
        self.assertEqual([len(delta) for delta in deltas], [16] * 62 + [8])
        self.assertEqual("".join(deltas), fixture["text"])
        self.assertEqual(stream["result"]["usage"], [2, 250, 0, 0, 252])

    def test_bootstrap_draws_whole_pairs(self):
        rows = []
        for index in range(self.policy["paired_batches"]):
            delay = 5000 * (1 + index)
            pi = {"latencies_ns": [delay], "cpu_ns": delay, "wall_ns": delay}
            rust = {name: value * 21 // 20 for name, value in pi.items() if name != "latencies_ns"}
            rust["latencies_ns"] = [delay * 21 // 20]
            rows.append({"pi": pi, "rust": rust})
        score = score_pairs(rows, self.policy)
        for name in ("p95_ns", "p99_ns", "cpu_ns_per_request"):
            self.assertEqual(score[name]["upper_95"], 1.05)
        self.assertAlmostEqual(score["requests_per_second"]["lower_95"], 20 / 21)
        self.assertTrue(all(metric["pass"] for metric in score.values()))
        with self.assertRaisesRegex(ValueError, "incomplete"):
            score_pairs(rows[:-1], self.policy)

    def test_threshold_uses_confidence_bound_without_rounding(self):
        pi = {"latencies_ns": [10000], "cpu_ns": 10000, "wall_ns": 10000}
        rust = {"latencies_ns": [11001], "cpu_ns": 11000, "wall_ns": 11112}
        score = score_pairs([{"pi": pi, "rust": rust}] * self.policy["paired_batches"], self.policy)
        self.assertFalse(score["p95_ns"]["pass"])
        self.assertFalse(score["p99_ns"]["pass"])
        self.assertTrue(score["cpu_ns_per_request"]["pass"])
        self.assertFalse(score["requests_per_second"]["pass"])
        self.assertEqual(nearest_rank(range(1, 20001), 0.05), 1000)

    def test_rejects_below_resolution_and_missing_operations(self):
        raw = {"latencies_ns": [10000], "cpu_ns": 2000, "wall_ns": 10000}
        validate_batch(raw, requests=1, wall_step=20, cpu_step=20, clock_units=100)
        with self.assertRaisesRegex(ValueError, "batch process CPU clock resolution"):
            validate_batch(raw, requests=1, wall_step=20, cpu_step=21, clock_units=100)
        with self.assertRaisesRegex(ValueError, "number of completed requests"):
            validate_batch(raw, requests=2, wall_step=20, cpu_step=20, clock_units=100)


if __name__ == "__main__":
    unittest.main()
