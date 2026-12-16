from copy import deepcopy
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from streaming.replay_transcript import correlate_ids, public_projection, wire_body


class TranscriptReplay(unittest.TestCase):
    def setUp(self):
        self.differences = []

    def check(self, case, field, actual, expected):
        if actual != expected:
            self.differences.append((case, field))

    def test_wrong_result_reference_is_not_renamed_as_a_matching_call(self):
        call = {"id": "wire-canonical"}
        result = {"toolCallId": "call-0"}
        self.assertEqual(correlate_ids([(True, False, call), (False, True, result)], "id", "toolCallId"),
                         ["wire-canonical"])
        self.assertEqual(call["id"], ["call", 0])
        self.assertEqual(result["toolCallId"], ["unmatched", "call-0"])

    def test_public_projection_checks_unknown_effect_before_masking_wording(self):
        rows = [{"role": "toolResult", "timestamp": "synthetic", "toolCallId": "pending",
                 "content": [{"type": "text", "text": "tool was never executed"}]}]
        original = deepcopy(rows)
        projected = public_projection(rows, "missing-chat", "rust", self.check)
        self.assertEqual(self.differences, [("missing-chat", "Rust unknown execution effect")])
        self.assertEqual(projected[0]["content"][0]["text"], "<missing result>")
        self.assertEqual(rows, original)

    def test_response_shorthand_preserves_tool_status_and_order(self):
        spec = {"id": "same-responses", "route": "responses"}
        request = {"body": {"input": [
            {"role": "user", "content": "hello"},
            {"type": "function_call", "id": "fc_1", "call_id": "c1", "status": "completed"},
            {"type": "function_call_output", "call_id": "c1", "output": "out"},
        ]}}
        complete = wire_body(spec, request, "rust", self.check)
        self.assertEqual(complete["input"][0]["content"], [{"type": "input_text", "text": "hello"}])
        self.assertEqual(complete["input"][1]["status"], "completed")
        del request["body"]["input"][1]["status"]
        self.assertNotEqual(complete, wire_body(spec, request, "rust", self.check))
        request["body"]["input"][1:] = reversed(request["body"]["input"][1:])
        self.assertEqual(wire_body(spec, request, "rust", self.check)["input"][1]["type"],
                         "function_call_output")
        self.assertEqual(self.differences, [])

    def test_anthropic_body_keeps_removal_order_and_detects_spurious_beta(self):
        spec = {"id": "anthropic-guidance-only", "route": "anthropic"}
        request = {"headers": {"anthropic-version": ["2023-06-01"], "anthropic-beta": ["inline-tools-2026-09-15"]},
                   "body": {"messages": [{"role": "user", "content": "u"}, {"role": "system", "content": [
                       {"type": "text", "text": "guidance"}, {"type": "tool_removal", "tool": {"name": "old"}},
                   ]}]}}
        body = wire_body(spec, request, "pi", self.check)
        self.assertEqual(self.differences, [(spec["id"], "pi inline-tool beta")])
        self.assertEqual([item["type"] for item in body["messages"][1]["content"]], ["text", "tool_removal"])


if __name__ == "__main__":
    unittest.main()
