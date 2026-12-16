import json
import unittest
from copy import deepcopy
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from streaming.replay_overflow import Checks, FIXTURE, compare_public, compare_request, exchange, wire_reply


class OverflowReplayTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.fixture = json.loads(FIXTURE.read_text(encoding="utf-8"))
        cls.cases = {case["id"]: case for case in cls.fixture["wire"]}

    def test_source_compares_decisions_independently_of_pattern_numbers(self):
        fixture = {"diagnostics": [["sample", "provider", "message", True, 1]], "usage": []}
        row = {"overflow": True, "withoutWindow": True, "recoverable": False}
        pi = {"diagnostics": {"sample": dict(row, hits=[2])}, "usage": {}}
        rust = {"diagnostics": {"sample": dict(row, hits=[1])}, "usage": {}}
        check = Checks()
        compare_public(check, fixture, pi, rust, published=False)
        self.assertEqual(check.differences, [])
        pi["diagnostics"]["sample"]["withoutWindow"] = False
        compare_public(check, fixture, pi, rust, published=False)
        self.assertEqual([diff["check"] for diff in check.differences],
                         ["sample diagnostic decisions (Rust vs Pi)"])

    def test_status_retries_and_cancel_are_before_stream_start(self):
        stop, events, posts, trace, raw, response_id = exchange(self.cases["chat-429-quota"])
        self.assertEqual((stop, events, posts, trace, raw, response_id),
                         ("error", ["error"], 2, ["payload", "response:429", "response:429", "event:error"], None, None))
        stop, events, posts, trace, _, _ = exchange(self.cases["chat-429-cancel"])
        self.assertEqual((stop, events, posts, trace),
                         ("aborted", ["error"], 1, ["payload", "response:429", "event:error"]))
        self.assertEqual(exchange(self.cases["chat-cancel-before"])[2:4], (0, ["event:error"]))

    def test_sse_failure_retains_delivered_text_without_success_tail(self):
        case = self.cases["responses-incomplete-filter"]
        stop, events, posts, _, raw, response_id = exchange(case)
        self.assertEqual((stop, events, posts, raw, response_id),
                         ("error", ["start", "text_start", "text_delta", "error"], 1,
                          "incomplete.content_filter", "fixture-terminal"))

    def test_request_projection_does_not_hide_lost_text_or_a_changed_limit(self):
        case = self.cases["responses-400-code"]
        route = self.fixture["routes"]["responses"]
        post = {
            "method": "POST", "path": "/responses-400-code/v1/responses",
            "headers": {"authorization": ["Bearer synthetic-overflow"]},
            "body": {"model": route["model"], "stream": True, "max_output_tokens": 64,
                     "input": [{"role": "user", "content": [{"type": "input_text", "text": "Continue"}]}]},
        }
        rust = deepcopy(post)
        rust["body"]["input"][0]["content"] = "Continue"
        check = Checks()
        self.assertEqual(compare_request(check, post, case, route, "Pi"),
                         compare_request(check, rust, case, route, "Rust"))
        self.assertEqual(check.differences, [])
        rust["body"]["input"][0]["content"] = ""
        rust["body"]["max_output_tokens"] = 1
        compare_request(check, rust, case, route, "Rust")
        self.assertEqual(len(check.differences), 2)

    def test_cerebras_empty_and_oversize_bodies_stay_distinct(self):
        name = self.fixture["routes"]["chat"]["model"]
        _, empty = wire_reply(self.cases["chat-cerebras-400-empty"], name)
        _, large = wire_reply(self.cases["chat-cerebras-400-large-body"], name)
        self.assertEqual(empty, b"")
        self.assertGreater(len(large), 8192)

    def test_responses_case_distinguishes_sse_sdk_and_data_errors(self):
        model = self.fixture["routes"]["responses"]["model"]
        _, data = wire_reply(self.cases["responses-stream-code"], model)
        _, named = wire_reply(self.cases["responses-named-error-code-only"], model)
        self.assertNotIn(b"event: error\n", data)
        self.assertIn(b"event: error\n", named)


if __name__ == "__main__":
    unittest.main()
