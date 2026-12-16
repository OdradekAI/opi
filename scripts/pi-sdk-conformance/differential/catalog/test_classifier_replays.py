"""Negative controls for classifier-cache and product-wire comparisons."""

import unittest
from copy import deepcopy
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from catalog import replay_classifier_cache as cache
from catalog import replay_classifier_routes as routes


class CacheComparison(unittest.TestCase):
    def setUp(self):
        self.case = {"pre-cancel": cache.fixture()["pre-cancel"][:1]}
        terminal = {
            "events": [["result", "aborted"]], "probability": None, "error": "cancelled",
            "cause": None, "api": "llama-cpp-classify", "provider": "llama-cpp",
            "id": "classifier-fixture", "requests": [], "released": [],
        }
        self.trace = {"pre-cancel": {"pi": {"before-dispatch": terminal},
                                     "rust": {"before-dispatch": terminal | {"cause": "cancelled"}}}}

    def test_pre_cancel_requires_one_terminal_and_no_payload(self):
        self.assertEqual(cache.validate(self.case, self.trace)["failures"], [])
        self.trace["pre-cancel"]["rust"]["before-dispatch"]["events"] = [
            ["payload", 256], ["result", "aborted"],
        ]
        self.assertEqual([item["path"].split("/")[-1] for item in cache.validate(self.case, self.trace)["failures"]],
                         ["ordered callbacks and terminal"])

    def test_cache_matrix_requires_both_runtimes(self):
        self.trace["pre-cancel"].pop("rust")
        with self.assertRaisesRegex(ValueError, "missing paired runtime"):
            cache.validate(self.case, self.trace)


class ProductComparison(unittest.TestCase):
    def test_comparator_rejects_same_wrong_bearer_and_out_of_order_result(self):
        scenario = routes.fixture("typesafe", ["jev-latest"])
        retry = next(step for step in scenario["steps"] if step["name"] == "retry")
        scenario["steps"] = [retry]
        response = {"api": routes.SYSTEM, "provider": "typesafe", "model": "jev-latest",
                    "probability": .8, "id": "retry-2-id", "error": None, "cause": None}
        clean = {
            "results": [{"name": "retry", "output": {
                "events": [["payload"], ["response", 503], ["response", 200], ["result", "stop"]],
                "result": response,
            }}],
            "requests": [
                {"path": "/typesafe/v1/systemone", "status": status,
                 "headers": {"authorization": f"Bearer {routes.KEY_A}", "x-fixture-step": "retry",
                             "content-type": "application/json"},
                 "body": {"fixture_hook": "applied", "model": "jev-latest"}}
                for status in (503, 200)
            ],
            "release": [["cancel", "disconnected"]], "errors": [], "missingWire": [],
        }
        trace = {"pi": clean, "rust": deepcopy(clean)}
        self.assertEqual(routes.compare("typesafe", scenario, trace)["failures"], [])
        for row in trace.values():
            row["requests"][0]["headers"]["authorization"] = "Bearer wrong-fixture-key"
        events = trace["rust"]["results"][0]["output"]["events"]
        events[2], events[3] = events[3], events[2]
        self.assertEqual([item["path"].split("/")[-1] for item in routes.compare("typesafe", scenario, trace)["failures"]],
                         ["credential", "event order and terminal", "credential"])


if __name__ == "__main__":
    unittest.main()
