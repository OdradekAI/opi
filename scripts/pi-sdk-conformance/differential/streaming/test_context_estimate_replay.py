"""Focused checks for the published context estimator comparison."""

from copy import deepcopy
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from streaming.replay_context_estimate import MEMBERS, SUCCESS, compare, estimate_fields, expected_cap, expected_usage


class ContextEstimateReplay(unittest.TestCase):
    def setUp(self):
        self.case = {"id": "wire", "route": "chat", "history": "empty"}
        self.fixture = {key: {} for key in ("text", "content", "usage", "messages", "histories")}
        self.fixture["wire"] = [self.case]
        self.body = {"model": "gpt-4o-mini", "stream": True, "max_tokens": 5904, "messages": []}
        self.post = {"id": "wire", "method": "POST", "path": "/wire/v1/chat/completions",
                     "headers": {"authorization": ["Bearer synthetic-context-estimate"]}, "body": self.body}
        self.row = {"id": "wire", "cap": 5904, "estimate": estimate_fields((0, 0, 0, None)), "stop": "stop",
                    "events": SUCCESS, "response": [200], "text": "fixture answer", "payload": [self.body]}
        self.pi = {"exports": MEMBERS, "rootReexports": [], "utility": {key: {} for key in
                   ("text", "content", "usage", "message", "history")},
                   "rows": [{**self.row, "usage": expected_usage(self.case, "Pi")}]}
        self.rust = {"utility": deepcopy(self.pi["utility"]),
                     "rows": [{**deepcopy(self.row), "usage": expected_usage(self.case, "Rust")}]}
        self.pi_wire, self.rust_wire = [self.post], deepcopy([self.post])

    def differences(self):
        report = compare(self.fixture, self.pi, self.rust, self.pi_wire, self.rust_wire, {}, {})
        return [row["field"] for row in report["differences"]]

    def test_source_behavior_does_not_assert_published_exports(self):
        self.pi["exports"] = []
        self.assertIn("Pi estimator exports", self.differences())
        report = compare(self.fixture, self.pi, self.rust, self.pi_wire, self.rust_wire, {}, {}, published=False)
        self.assertEqual(report["differences"], [])

    def test_unchanged_observations(self):
        self.assertEqual(self.differences(), [])

    def test_equal_totals_do_not_hide_a_rounded_tail_difference(self):
        self.rust["rows"][0]["estimate"] = estimate_fields((0, 0, 1, None))
        self.assertEqual(self.differences(), ["estimate"])

    def test_wire_limit_must_match_arithmetic_even_when_both_peers_agree(self):
        for observation in (self.pi, self.rust):
            observation["rows"][0]["payload"][0]["max_tokens"] = 5000
        self.rust_wire[0]["body"]["max_tokens"] = 5000
        self.assertEqual(self.differences(), ["Pi request limit", "Rust request limit"])

    def test_explicit_zero_is_distinct_from_no_reasoning_bucket(self):
        self.rust["rows"][0]["usage"]["reasoning"] = 0
        self.assertEqual(self.differences(), ["Rust returned usage"])

    def test_unexpected_extra_post_fails_before_comparing_rows(self):
        self.rust_wire.append(deepcopy(self.rust_wire[0]))
        self.assertEqual(self.differences(), ["Rust POST sequence"])

    def test_fixed_proportional_fallback_and_exhausted_room(self):
        self.assertEqual(expected_cap(self.case, 1006), 4898)
        self.assertEqual(expected_cap({"window": 200000, "modelMax": 200000}, 66002), 124097)
        self.assertEqual(expected_cap({"window": 200000, "modelMax": 200000}, 160000), 32768)
        self.assertEqual(expected_cap(self.case, 12002), 1)
        self.assertEqual(expected_cap({"maxTokens": 0}, 12002), 0)


if __name__ == "__main__":
    unittest.main()
