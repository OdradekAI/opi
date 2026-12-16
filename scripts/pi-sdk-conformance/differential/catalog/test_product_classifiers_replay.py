import copy
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from catalog.replay_product_classifiers import CASES, CONTEXT, PROVIDER, SYSTEM, SYSTEM_ONE, compare, replies, wire


class ProductClassifierReplayTests(unittest.TestCase):
    def setUp(self):
        self.steps = CASES["cancel-body"][3]
        self.replies = replies(self.steps)
        identity = {"provider": PROVIDER, "model": self.steps[0]["id"], "api": "openai-decisions"}
        self.trace = {"result": [
            {"name": "cancel-body", "output": {
                "events": [["payload"], ["response", 200, "cancel-body-1"], ["result", "aborted"]],
                "result": {**identity, "responseId": None, "probability": None, "usage": None,
                           "cost": None, "error": "aborted"},
            }},
            {"name": "recovery", "output": {
                "events": [["payload"], ["response", 200, "recovery-1"], ["result", "stop"]],
                "result": {**identity, "model": SYSTEM, "api": SYSTEM_ONE, "responseId": "recovery-1-id",
                           "probability": .8, "usage": [300, 40, 1600, 100, 2040], "cost": .00058, "error": None},
            }},
        ], "release": [["cancel-body", "disconnected"], ["recovery", "body-after-head"]]}

    def test_cancellation_and_recovery(self):
        self.assertEqual(len(compare("rust", self.trace, self.steps, self.replies)), 2)

    def test_terminal_must_follow_response_head(self):
        events = self.trace["result"][0]["output"]["events"]
        events[1], events[2] = events[2], events[1]
        with self.assertRaisesRegex(ValueError, "ordering"):
            compare("pi", self.trace, self.steps, self.replies)

    def test_held_connection_must_be_released(self):
        self.trace["release"].pop(0)
        with self.assertRaisesRegex(ValueError, "connection release"):
            compare("rust", self.trace, self.steps, self.replies)

    def test_wire_must_use_the_current_account(self):
        reply = self.replies[-1]
        host = "127.0.0.1:1234"
        trace = {"origin": f"http://{host}", "requests": [{"path": reply.path, "status": 200,
                 "body": {"model": SYSTEM, "fixture_hook": "applied", "state": CONTEXT["state"],
                          "questions": {"approved": {**CONTEXT["questions"]["approved"], "type": "noul"}}},
                 "headers": {"authorization": f"Bearer tid=fixture-a;proxy-ep={host}/account-a;",
                             "x-fixture-option": "product-sdk", "x-fixture-step": "recovery"}}]}
        self.assertEqual(len(wire("rust", trace, [reply])), 1)
        stale = copy.deepcopy(trace)
        stale["requests"][0]["headers"]["authorization"] = "Bearer synthetic-wrong-account"
        with self.assertRaisesRegex(ValueError, "request-time account bearer"):
            wire("rust", stale, [reply])


if __name__ == "__main__":
    unittest.main()
