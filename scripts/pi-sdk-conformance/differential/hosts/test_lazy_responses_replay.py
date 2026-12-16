"""Negative controls for the named lazy Responses differential."""

from copy import deepcopy
import json
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from hosts.replay_lazy_responses import CASES, TEST, observe_log


def log(trace, *, red=False, skip=False):
    summary = (
        "FAILED. 0 passed; 1 failed; 0 ignored;" if red else
        "ok. 0 passed; 0 failed; 0 ignored;" if skip else
        "ok. 1 passed; 0 failed; 0 ignored;"
    )
    return f"test {TEST} ... LAZY_RESPONSES_PAIR {json.dumps(trace)}\ntest result: {summary}\n"


class LazyResponsesReplay(unittest.TestCase):
    def setUp(self):
        cases = [
            {"case": name, "reasoning": "medium" if name != "direct" else None,
             "hooks": [["payload"], ["response", 200]] if name == "reuse" else []}
            for name in CASES
        ]
        self.trace = {"pi": {"cases": cases}, "rust": deepcopy(cases),
                      "wire": [{"case": name} for name in CASES[3:]]}

    def test_counts_green_and_specific_red(self):
        self.assertEqual(observe_log(log(self.trace), False), self.trace)
        for row in self.trace["rust"][:-1]:
            row["reasoning"] = "high"
        self.assertEqual(observe_log(log(self.trace, red=True), True), self.trace)
        with self.assertRaisesRegex(ValueError, "requested level|Rust level"):
            observe_log(log(self.trace), False)

    def test_zero_executed_rejected(self):
        with self.assertRaisesRegex(ValueError, "executed test count"):
            observe_log(log(self.trace, skip=True), False)

    def test_missing_callback_rejected(self):
        self.trace["rust"][-2]["hooks"].pop()
        with self.assertRaisesRegex(ValueError, "remaining observations"):
            observe_log(log(self.trace), False)

    def test_extra_model_send_rejected(self):
        self.trace["wire"].append({"case": "reuse"})
        with self.assertRaisesRegex(ValueError, "actual model requests"):
            observe_log(log(self.trace), False)
