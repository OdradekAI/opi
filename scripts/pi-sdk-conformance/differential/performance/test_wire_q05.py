import copy
import json
import unittest
from unittest.mock import Mock
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from performance.measure_wire_q05 import FIXTURE, Child, check_preflight, checked_peer, route_fixture, signature
from performance.wire_q05_compare import normalized_request


def text_row():
    policy = json.loads(FIXTURE.read_text(encoding="utf-8"))
    fixture = route_fixture(policy, policy["routes"]["openai-chat-sse"], "http://127.0.0.1:32000")
    events = [["start"], ["text_start", 0], *[["text_delta", 0, chunk] for chunk in fixture["chunks"]],
              ["text_end", 0, fixture["text"]], ["done", "stop"]]
    result = {
        "provider": "openai", "model": "gpt-4o", "api": "openai-completions", "response_id": "q05_response",
        "stop": "stop", "raw_stop": "stop", "content": [["text", fixture["text"]]], "error": None,
        "usage": [10, 5, 0, 0, 15], "cost": [0] * 5,
    }
    trace = {"events": events, "eof": True, "delivery": "message", "cause": None, "result": result}
    wire = {
        "kind": "http", "method": "POST", "path": "/v1/chat/completions",
        "headers": {"authorization": f"Bearer {fixture['route']['key']}"},
        "body": {"model": "gpt-4o", "messages": [{"role": "user", "content": fixture["prompt"]}],
                 "max_completion_tokens": 128, "stream": True},
    }
    peer = {"requests": 1, "upgrades": 0, "open": 0, "released": 0, "faults": [],
            "routes": {"http POST /v1/chat/completions": 1}, "wire": [wire]}
    rust = {"peer": peer, "traces": [trace], "signatures": [signature(events)]}
    pi = copy.deepcopy(rust)
    pi["peer"]["wire"][0]["body"]["messages"][0]["content"] = [{"type": "text", "text": fixture["prompt"]}]
    return {"workload": "text", "concurrency": 1, "pi": pi, "rust": rust}, fixture


class WireQ05Test(unittest.TestCase):
    def test_bedrock_http2_proof_requires_alpn_and_allows_the_authority_signature(self):
        policy = json.loads(FIXTURE.read_bytes())
        route = policy["routes"]["bedrock-converse-stream"] | {"http2": True}
        fixture = route_fixture(policy, route, "https://127.0.0.1:32000")
        peer = {"requests": 1, "routes": {f"http POST {route['path']}": 1},
                "upgrades": 0, "open": 0, "released": 0, "faults": [], "http2": 1}
        checked_peer({"peer": peer}, route, "text", 1)
        with self.assertRaisesRegex(ValueError, "ALPN HTTP/2 requests"):
            checked_peer({"peer": peer | {"http2": 0}}, route, "text", 1)
        wire = {"kind": "http", "headers": {"x-amz-security-token": "q05-fixture-session",
                "authorization": "AWS4-HMAC-SHA256 Credential=Q05FIXTUREACCESS/20261210/us-west-2/bedrock/aws4_request, "
                "SignedHeaders=:authority;x-amz-date, Signature=" + "a" * 64},
                "body": {"inferenceConfig": {"maxTokens": fixture["max_tokens"]},
                         "messages": [{"role": "user", "content": [{"text": fixture["prompt"]}]}]}}
        normalized_request(wire, fixture, "text", "pi")
        fixture["route"]["http2"] = False
        with self.assertRaisesRegex(ValueError, "signed Bedrock request"):
            normalized_request(wire, fixture, "text", "pi")

    def test_closing_failed_child_preserves_the_reported_failure(self):
        child = Child.__new__(Child)
        child.process = Mock()
        child.process.poll.return_value = 1
        child.process.stdin.close.side_effect = BrokenPipeError
        child.close()
        child.process.stdout.close.assert_called_once_with()

    def test_single_block_wire_difference_preserves_ordered_text(self):
        row, fixture = text_row()
        check_preflight(row, fixture)

    def test_acceptance_rejects_wrong_actual_request(self):
        row, fixture = text_row()
        row["rust"]["peer"]["wire"][0]["body"]["max_completion_tokens"] = 127
        with self.assertRaisesRegex(ValueError, "request output limit"):
            check_preflight(row, fixture)

    def test_acceptance_rejects_duplicate_wire_attempt(self):
        row, fixture = text_row()
        row["pi"]["peer"]["requests"] = 2
        with self.assertRaisesRegex(ValueError, "actual model request count"):
            check_preflight(row, fixture)

    def test_acceptance_rejects_event_sequence_change_with_same_result(self):
        row, fixture = text_row()
        event = row["pi"]["traces"][0]["events"]
        del event[-2]
        row["pi"]["signatures"][0] = signature(event)
        with self.assertRaisesRegex(ValueError, "four output chunks in order"):
            check_preflight(row, fixture)

    def test_acceptance_rejects_missing_eof_despite_equal_content(self):
        row, fixture = text_row()
        row["rust"]["traces"][0]["eof"] = False
        with self.assertRaisesRegex(ValueError, "consumed EOF"):
            check_preflight(row, fixture)


if __name__ == "__main__":
    unittest.main()
