import copy
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from performance.measure_catalog_refresh_q05 import POLICY, read_json, score, validate_trace


class CatalogRefreshScoreTests(unittest.TestCase):
    def test_each_budget_requires_its_own_passing_bound(self):
        policy = read_json(POLICY)
        row = {"pi": {"wall_ns": 100, "cpu_ns": 100},
               "rust": {"wall_ns": 109, "cpu_ns": 111}}
        results = score([row] * policy["scored_pairs"], policy)
        self.assertTrue(results["wall_ns_per_refresh"]["pass"])
        self.assertFalse(results["cpu_ns_per_refresh"]["pass"])

    def test_rejects_an_incomplete_pair_set(self):
        policy = read_json(POLICY)
        with self.assertRaisesRegex(ValueError, "complete paired batches"):
            score([{}] * (policy["scored_pairs"] - 1), policy)


class CatalogRefreshTraceTests(unittest.TestCase):
    def setUp(self):
        self.fixture = {"exceptional_provider": "a",
                        "old": {"a": ["old-a"], "b": ["old-b"]},
                        "fresh": {"a": ["new-a"], "b": ["new-b"]}}

        def view(a, b):
            return {
                "visible": {"a": [a], "b": [b]},
                "store": {"a": {"models": [a], "checkedAt": 1},
                          "b": {"models": [b], "checkedAt": 1}},
            }

        seed = view("old-a", "old-b")
        prefix = dict(view("old-a", "new-b"), attempts=["a", "b"])
        record = dict(view("old-a", "new-b"), seed=seed, prefix=prefix,
                      aborted=True, attempts=["a", "b"], errors={}, elapsed_wall_ms=[0, 2])
        pi, rust = copy.deepcopy(record), copy.deepcopy(record)
        pi["seed_writes"] = ["a", "b"]
        pi["writes"] = pi["prefix"]["writes"] = ["b"]
        rust["seed"]["revision"] = 2
        rust["revision"] = rust["prefix"]["revision"] = 3
        self.row = {"scenario": "held-cancel", "pi": pi, "rust": rust}

    def test_acknowledged_peer_survives_cancellation(self):
        validate_trace(self.row, self.fixture)
        self.row["rust"]["revision"] += 1
        with self.assertRaisesRegex(ValueError, "Rust provider write count"):
            validate_trace(self.row, self.fixture)

    def test_rejects_stale_or_unobserved_peer_before_release(self):
        self.row["pi"]["prefix"]["visible"]["b"] = ["old-b"]
        with self.assertRaisesRegex(ValueError, "pi visible rows for b"):
            validate_trace(self.row, self.fixture)


if __name__ == "__main__":
    unittest.main()
