import json
import unittest
import sys
from pathlib import Path

if not __package__:
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from auth.replay_copilot_headers import FIXTURE, canonical_body, expand, expected_headers, trace_shape


class CopilotHeadersReplay(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.fixture = json.loads(FIXTURE.read_text(encoding="utf-8"))
        cls.cases = {case["id"]: case for case in expand(cls.fixture)}

    def test_wire_projection_and_pure_inputs_have_different_boundaries(self):
        for api in self.fixture["models"]:
            with self.subTest(api=api):
                header = lambda name: expected_headers(self.fixture, self.cases[f"{api}-{name}"], "rust")
                self.assertEqual(header("collapse")["x-initiator"], ["user"])
                self.assertEqual(header("native-blank")["x-initiator"], ["agent"])
                self.assertEqual(header("error-history")["x-initiator"], ["agent"])
                self.assertEqual(header("history-vision")["copilot-vision-request"], ["true"])
                self.assertEqual(header("tool-trailing")["x-initiator"], ["agent"])

    def test_scoped_header_differences(self):
        case = self.cases["anthropic-messages-manage-vision"]
        self.assertIsNone(expected_headers(self.fixture, case, "pi")["copilot-vision-request"])
        self.assertEqual(expected_headers(self.fixture, case, "rust")["copilot-vision-request"], ["true"])
        env = expected_headers(self.fixture, self.cases["openai-responses-env-401"], "rust")["authorization"]
        account = expected_headers(self.fixture, self.cases["openai-responses-oauth-401"], "rust")["authorization"]
        self.assertNotEqual(env, account)

    def test_body_normalization_preserves_order_and_image_fields(self):
        body = {"input": [
            {"role": "user", "content": "question"},
            {"role": "assistant", "type": "message", "id": "msg_pi_2", "content": []},
            {"role": "assistant", "type": "message", "id": "msg_provider_3", "content": []},
            {"type": "function_call_output", "call_id": "call_lookup", "output": [{
                "type": "input_image", "image_url": "data:image/png;base64,AA==", "detail": "auto",
            }]},
        ]}
        result = canonical_body("openai-responses", body)["input"]
        self.assertEqual(result[0]["content"], [{"type": "input_text", "text": "question"}])
        self.assertNotIn("id", result[1])
        self.assertEqual(result[2]["id"], "msg_provider_3")
        self.assertEqual(result[3], body["input"][3])
        self.assertEqual(body["input"][0]["content"], "question")

    def test_cancellation_and_denial_phases(self):
        case = self.cases["openai-completions-cancel-on-response"]
        self.assertEqual(trace_shape(case, "pi", True), [["payload"], ["response", 200], ["event", "start"], ["event", "error"]])
        self.assertEqual(trace_shape(case, "rust", True), [["payload"], ["response", 200], ["event", "error"]])
        case = self.cases["anthropic-messages-manage-assembled"]
        self.assertEqual(trace_shape(case, "rust", False), [["assembled"], ["event", "error"]])


if __name__ == "__main__":
    unittest.main()
