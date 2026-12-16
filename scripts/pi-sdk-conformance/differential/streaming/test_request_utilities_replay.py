"""Negative coverage for the request-utilities evidence comparator."""

import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from streaming.replay_request_utilities import causal_order, comparable_body, expected_boundary, normalize_ids


class RequestUtilityEvidence(unittest.TestCase):
    def setUp(self):
        self.mismatches = []

    def check(self, case, field, actual, expected):
        if actual != expected:
            self.mismatches.append((case, field))

    def test_responses_text_projection_catches_rewritten_text(self):
        test = {"id": "responses-default", "route": "responses"}
        wire = {"input": [{"role": "user", "content": "changed"}]}
        comparable_body(test, wire, "Rust", self.check)
        self.assertEqual(self.mismatches, [(test["id"], "Rust Responses text representation")])

    def test_anthropic_no_cache_rejects_an_extra_cache_marker(self):
        test = {"id": "anthropic-budget-context", "route": "anthropic"}
        wire = {"messages": [{"content": [{"type": "text", "text": "hello", "cache_control": {"type": "ephemeral"}}]}]}
        comparable_body(test, wire, "Rust", self.check)
        self.assertEqual(self.mismatches, [(test["id"], "Rust Anthropic text block without cache")])

    def test_public_delta_cannot_overtake_the_raw_observer(self):
        test = {"id": "chat-default", "route": "chat"}
        trace = {"stop": "stop", "timeline": ["event:text_delta", "raw:chat:text:exit"]}
        causal_order("Pi", test, trace, self.check)
        self.assertEqual(self.mismatches, [(test["id"], "Pi raw:chat:text:exit before event:text_delta")])

    def test_response_rejection_and_protected_header_have_separate_boundaries(self):
        protected = {"id": "chat-protected-header", "fail": "protected-header"}
        self.assertEqual(expected_boundary(protected, "Rust"), (0, [], ["error"], "error"))
        self.assertEqual(expected_boundary(protected, "Pi")[:2], (1, [200]))
        rejected = {"id": "chat-retry-response-error", "reply": "retry", "fail": "response"}
        self.assertEqual(expected_boundary(rejected, "Rust"), (1, [429], ["error"], "error"))

    def test_uuid_rejects_a_wrong_variant_or_reused_sequence(self):
        value = {"value": "00000000-0001-7000-8000-000000000000"}
        with self.assertRaisesRegex(ValueError, "sequence"):
            normalize_ids([value, value])
        with self.assertRaisesRegex(ValueError, "version/variant"):
            normalize_ids([{"value": "00000000-0001-7000-c000-000000000000"}])


if __name__ == "__main__":
    unittest.main()
