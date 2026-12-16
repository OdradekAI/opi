"""Verify that the catalog comparison surfaces missing records and field drift."""

import copy
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from catalog.replay_model_catalog import public_comparison


class CatalogComparisonTests(unittest.TestCase):
    def setUp(self):
        self.key = ("fixture", "chat", "same-id")
        self.record = {"id": "same-id", "api": "openai-responses", "type": "chat",
                       "provider": "fixture", "input": ["text"], "maxTokens": 4,
                       "thinkingLevelMap": {"off": None, "high": "high"},
                       "cost": {"input": 1, "output": 2, "cacheRead": 0, "cacheWrite": 1,
                                "tiers": [{"inputTokensAbove": 100, "input": 2, "output": 4,
                                           "cacheRead": 0, "cacheWrite": 2}]}}

    def test_equal_ids_under_distinct_operations_still_compare(self):
        image = {**self.record, "type": "image", "api": "openrouter-images"}
        table = {self.key: self.record, ("fixture", "image", "same-id"): image}
        result = public_comparison(table, copy.deepcopy(table))
        self.assertEqual(result["counts"]["equal"], 2)
        self.assertEqual(result["providers"]["fixture"]["pi"], {"chat": 1, "image": 1})

    def test_missing_row_and_different_api_are_reported(self):
        renamed = {**self.record, "id": "new-id"}
        wrong_api = {**self.record, "api": "wrong-route"}
        result = public_comparison({self.key: wrong_api}, {
            self.key: self.record, ("fixture", "chat", "new-id"): renamed,
        })
        self.assertEqual(result["only_reference"], [{"provider": "fixture", "type": "chat", "id": "new-id"}])
        self.assertEqual(result["requested_fields"], {"api": 1})

    def test_cache_tier_and_explicit_null_are_compared(self):
        wrong = copy.deepcopy(self.record)
        wrong["cost"]["tiers"][0]["cacheRead"] = 0.1
        del wrong["thinkingLevelMap"]["off"]
        result = public_comparison({self.key: wrong}, {self.key: self.record})
        self.assertEqual(result["requested_rows_changed"], 1)
        self.assertEqual(result["requested_fields"], {"cost": 1, "thinkingLevelMap": 1})
        self.assertEqual(result["changed"][0]["fields"], [
            {"path": ["cost", "tiers", 0, "cacheRead"], "opi": 0.1, "reference": 0},
            {"path": ["thinkingLevelMap", "off"], "reference": None},
        ])


if __name__ == "__main__":
    unittest.main()
