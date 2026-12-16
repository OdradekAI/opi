from copy import deepcopy
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from catalog.replay_models_dispatch import compare


class ModelsDispatchReplayTest(unittest.TestCase):
    def setUp(self):
        self.case = {
            "id": "case", "provider": "dispatch-b", "wire": "responses", "entry": "streamSimple",
        }
        request = {
            "id": "case", "path": "/dispatch-b/v1/responses", "method": "POST",
            "headers": {
                "Authorization": "Bearer synthetic-dispatch-b", "x-layer": "call",
                "x-model": "declared", "x-transformed": "call", "x-resolver": "dispatch-b",
            },
            "body": {
                "model": "gpt-4o-mini", "input": [{"role": "user", "content": "Dispatch this"}],
                "user": "fixture-transformed-payload",
            },
        }
        row = {
            "id": "case", "catalogMember": False, "eager": False,
            "trace": ["auth", "headers", "payload", "response:200", "settled"],
            "events": ["start", "text_start", "text_delta", "text_end", "done"],
            "result": {
                "outcome": "ok", "provider": "dispatch-b", "model": "gpt-4o-mini",
                "wire": "openai-responses", "stop": "stop", "error": None,
                "text": "fixture answer", "usage": [12, 3, 0, 0], "responseId": "dispatch-response",
                "apiKind": "OpenAi", "usageReported": True,
            },
        }
        self.runs = {"rust": {"rows": [row], "wire": [request]},
                     "pi": deepcopy({"rows": [row], "wire": [request]})}
        pi = self.runs["pi"]
        pi["rows"][0].update(catalogMember=True, exactApi=True)
        pi["rows"][0]["result"]["outcome"] = "message"
        pi["wire"][0]["body"]["input"][0]["content"] = [{"type": "input_text", "text": "Dispatch this"}]

    def test_text_shorthand_is_the_allowed_wire_spelling_difference(self):
        self.assertEqual(compare([self.case], self.runs), [])

    def test_reordered_callbacks_do_not_pass(self):
        trace = self.runs["rust"]["rows"][0]["trace"]
        trace[1], trace[2] = trace[2], trace[1]
        self.assertTrue(any("auth/callback/settlement stages" in issue
                            for issue in compare([self.case], self.runs)))

    def test_wrong_credential_and_duplicate_request_do_not_pass(self):
        request = self.runs["rust"]["wire"][0]
        request["headers"]["Authorization"] = "Bearer synthetic-wrong"
        self.assertTrue(any("actual dispatched key" in issue for issue in compare([self.case], self.runs)))
        self.runs["rust"]["wire"].append(deepcopy(request))
        self.assertTrue(any("actual POST count" in issue for issue in compare([self.case], self.runs)))

    def test_terminal_wire_and_payload_fields_must_survive(self):
        self.runs["rust"]["rows"][0]["result"]["wire"] = None
        self.runs["rust"]["wire"][0]["body"]["service_tier"] = "wrong"
        issues = compare([self.case], self.runs)
        self.assertTrue(any("terminal wire" in issue for issue in issues))
        self.assertTrue(any("actual request mismatch" in issue for issue in issues))


if __name__ == "__main__":
    unittest.main()
